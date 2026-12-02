use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use delegate_tui::app::{App, Overlay, WriteAction};
use delegate_tui::data::{parse_lane_json, parse_status_jsonl, parse_status_jsonl_at};
use delegate_tui::model::*;
use delegate_tui::ui;
use delegate_tui::width::display_width;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::path::{Path, PathBuf};

const REPO_A_JSONL: &str = r#"
{"run":"20261122-100000-api-r1","name":"接口鉴权","state":"rejected","mode":"write","modelName":"sol","elapsedSeconds":300,"ageSeconds":3600}
{"run":"20261122-103000-api-r2","name":"reply to 接口鉴权","parent":"20261122-100000-api-r1","chainName":"接口鉴权","chainRound":2,"state":"delivered","finishedAt":"2026-11-22T10:40:00Z","mode":"write","tier":"write","modelName":"neon","elapsedSeconds":640,"ageSeconds":820,"worktree":"/tmp/wt/api-r2","files":["crates/api/src/auth.rs","crates/api/src/routes.rs","tests/api_auth.rs"],"changes":{"files":3,"added":182,"deleted":24},"pendingChanges":{"files":3,"added":182,"deleted":24},"shape":{"dirs":[{"path":"crates/api","added":132,"deleted":20},{"path":"tests","added":50,"deleted":4}]},"accept":{"command":"cargo test -p api","ok":true,"exitCode":0},"promptProtectedPaths":["migrations/"],"result":"/tmp/r2/result.md","resultChars":420,"next":"review delegate diff 20261122-103000-api-r2 --total, then merge with delegate apply 20261122-103000-api-r2"}
{"run":"20261122-104500-worker","name":"后台任务调度器","state":"running","mode":"write","tier":"write","modelName":"sol","elapsedSeconds":815,"ageSeconds":815,"idleSeconds":18,"turns":12,"last":"bash: cargo test --workspace","files":["crates/worker/src/sched.rs"]}
{"run":"20261122-105000-wait-q","name":"等待容量队列","state":"waiting","mode":"write","tier":"write","modelName":"neon","ageSeconds":90,"queue":{"reason":"model capacity","ahead":1}}
{"run":"20261122-090000-done-ok","name":"旧迁移脚本","state":"delivered","applied":true,"appliedBy":"delegate","mode":"write","modelName":"sol","elapsedSeconds":210,"ageSeconds":7410,"changes":{"files":1,"added":12,"deleted":3},"accept":{"command":"scripts/verify.sh","ok":true,"exitCode":0}}
"#;

const REPO_B_JSONL: &str = r#"
{"run":"20261122-104800-ui-fix","name":"移动端样式修正","state":"rejected","mode":"write","tier":"write","modelName":"neon","elapsedSeconds":320,"ageSeconds":500,"protectViolation":["packages/theme/tokens.css"],"changes":{"files":2,"added":44,"deleted":11},"accept":{"command":"pnpm test","ok":false,"exitCode":1},"next":"protected paths were changed; restore them then delegate reply 20261122-104800-ui-fix"}
"#;

fn make_sample_app() -> App {
    let fixed_now = parse_iso_utc_epoch("2026-11-22T10:43:00Z");
    let repo_a = parse_status_jsonl_at(
        Path::new("/home/dev/demo-api"),
        "~/demo-api",
        REPO_A_JSONL,
        fixed_now,
    );
    let repo_b = parse_status_jsonl_at(
        Path::new("/home/dev/web-app"),
        "~/web-app",
        REPO_B_JSONL,
        fixed_now,
    );
    let lane = parse_lane_json(
        r#"{"maxHeavy":6,"heavyJobs":94,"threads":96,"budget":94,"poolTokens":88,"heavyJobsExplicit":false,"concurrencySummary":"线程 96 − 2 = 94 · 令牌 88/88 空闲 31","pool":{"target":88,"total":88,"free":31,"borrowed":57,"leases":[{"rank":1,"used":61,"share":62},{"rank":2,"used":31,"share":31}]},"local":[{"label":"demo-api: cargo test","since":"2026-11-22T10:40:00Z","running":true,"rank":1,"used":61,"share":62},{"label":"web-app: cargo build","since":"2026-11-22T10:41:00Z","running":true,"rank":2,"used":31,"share":31}],"remoteMaxHeavy":4,"remote":[]}"#,
    )
    .unwrap();
    let snap = AppSnapshot {
        repos: vec![repo_a, repo_b],
        lane,
        host_load: Some(HostLoad {
            load1_tenths: 18,
            load5_tenths: 14,
            load15_tenths: 11,
            mem_used_tenths_gib: Some(225),
            mem_total_tenths_gib: Some(640),
        }),
        refreshed_at: "10:52:00".to_string(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/demo-api"),
        5,
    );
    // Cache Markdown result for api-r2 specifically (regardless of default sort order)
    if let Some(run) = app
        .snapshot
        .repos
        .iter()
        .flat_map(|r| r.runs.iter())
        .find(|r| r.run == "20261122-103000-api-r2")
        .cloned()
    {
        app.result_cache.insert(
            run.cache_key(),
            Ok("## 核心结论\n\n**已完成接口鉴权改造**，详见 [`crates/api/src/auth.rs`](file:///tmp/auth.rs) 与 `cargo test -p api`。\n\n- 覆盖空令牌、过期令牌与合法请求。".to_string()),
        );
    }
    app
}

fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, app)).unwrap();
    let buf = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut row = String::new();
        let mut x = 0u16;
        while x < width {
            let sym = buf[(x, y)].symbol();
            row.push_str(sym);
            let step = display_width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        lines.push(row.trim_end().to_string());
    }
    lines.join("\n")
}

#[test]
fn snapshot_wide_screen_renders_rounded_borders_bars_relative_time_and_lane_meter() {
    use delegate_tui::app::ViewTab;

    let mut app = make_sample_app();
    // Default tab is Overview (`1 总览`); jumping to a run switches to Work (`2 工作`).
    assert_eq!(app.tab, ViewTab::Overview);
    assert!(app.jump_to_run_by_id("20261122-103000-api-r2"));
    assert_eq!(app.tab, ViewTab::Work);
    let screen = render_to_string(&mut app, 160, 34);

    // Rounded borders & unified 4-tab top bar with fixed pulse counts
    assert!(screen.contains('╭') && screen.contains('╰'), "{screen}");
    assert!(screen.contains("delegate"), "{screen}");
    assert!(screen.contains("1 总览") && screen.contains("2 工作"), "{screen}");
    assert!(!screen.contains("3 运行"), "Runs tab must be removed:\n{screen}");
    assert!(screen.contains("待主控 2"), "{screen}");
    assert!(screen.contains("在跑 1"), "{screen}");
    assert!(screen.contains("排队 1"), "{screen}");

    // Unregistered group auto-expanded: active/pending runs on top (multi-round shows current #2 only), converged merged run folded
    assert!(screen.contains("▾ 未登记 5 条"), "{screen}");
    assert!(screen.contains('▎'), "{screen}");
    assert!(screen.contains("#2"), "{screen}");
    assert!(!screen.contains("第2轮·reply"), "verbose English reply suffix must be removed:\n{screen}");
    assert!(screen.contains("保?"), "{screen}");
    assert!(screen.contains("验✓"), "{screen}");
    assert!(screen.contains("保!"), "{screen}");
    assert!(screen.contains("验✗"), "{screen}");
    assert!(screen.contains("复2·待合入"), "{screen}");
    assert!(!screen.contains("未合"), "redundant trailing 未合 column must be removed:\n{screen}");
    assert!(
        screen.contains("▸ 历史已收敛 1 条（Space 展开）"),
        "converged merged run should default-fold under 历史已收敛:\n{screen}"
    );

    // Right detail pane renders Markdown cleanly (no raw **, `, ##, or file:///)
    assert!(screen.contains("结论摘要"), "{screen}");
    assert!(screen.contains("核心结论"), "{screen}");
    assert!(screen.contains("已完成接口鉴权改造"), "{screen}");
    assert!(!screen.contains("**"), "raw markdown bold leaked: {screen}");
    assert!(!screen.contains('`'), "raw markdown backtick leaked: {screen}");
    assert!(!screen.contains("##"), "raw markdown heading leaked: {screen}");
    assert!(!screen.contains("file:///"), "raw markdown link URL leaked: {screen}");
    assert!(screen.contains("验收 ✓ cargo test -p api"), "{screen}");
    assert!(!screen.contains("最近命令"), "accept command should not duplicate under 最近命令: {screen}");
    assert!(screen.contains("改动分布"), "{screen}");
    assert!(screen.contains("crates/api"), "{screen}");
    assert!(screen.contains("下一步"), "{screen}");

    // Bottom bar mini lane meter + pool tokens + per-command shares + host load + time
    assert!(screen.contains("Lane ██░░░░ 2/6"), "{screen}");
    assert!(screen.contains("令牌 88/88 空闲 31"), "{screen}");
    assert!(screen.contains("#1 61/62 · #2 31/31"), "{screen}");
    assert!(!screen.contains("demo-api: cargo test"), "active label should not crowd bottom bar: {screen}");
    assert!(screen.contains("负载 1.8 1.4"), "{screen}");
    assert!(screen.contains("10:52:00"), "{screen}");
}

#[test]
fn snapshot_narrow_80_columns_uses_readable_stacked_layout() {
    let mut app = make_sample_app();
    assert!(app.jump_to_run_by_id("20261122-103000-api-r2"));
    let screen = render_to_string(&mut app, 80, 30);
    assert_lines_fit_width(&screen, 80);

    assert!(screen.contains("工作表"), "{screen}");
    assert!(screen.contains("未登记 5 条"), "{screen}");
    assert!(screen.contains("接口鉴权"), "{screen}");
    assert!(screen.contains("Lane ██░░░░ 2/6"), "{screen}");
    assert!(screen.contains("令牌 88/88 闲31"), "{screen}");
    assert!(screen.contains("1-4切页"), "{screen}");
}

#[test]
fn snapshot_overlays_result_diff_and_command_modal() {
    let mut app = make_sample_app();
    assert!(app.jump_to_run_by_id("20261122-103000-api-r2"));

    // Command modal ('a')
    app.open_command_modal(WriteAction::Apply);
    let modal_screen = render_to_string(&mut app, 110, 28);
    assert!(modal_screen.contains("合入 (apply)"), "{modal_screen}");
    assert!(modal_screen.contains("apply 20261122-103000-api-r2"), "{modal_screen}");
    assert!(modal_screen.contains("y/Enter 复制"), "{modal_screen}");

    // Diff stat overlay
    app.overlay = Overlay::DiffStat {
        run_id: "20261122-103000-api-r2".into(),
        title: "接口鉴权".into(),
        content: " crates/api/src/auth.rs | 120 ++++++++++---\n tests/api_auth.rs      |  54 +++++\n 2 files changed, 160 insertions(+), 14 deletions(-)".into(),
        scroll: 0,
    };
    let diff_screen = render_to_string(&mut app, 110, 28);
    assert!(diff_screen.contains("Diff 统计 · 接口鉴权"), "{diff_screen}");
    assert!(diff_screen.contains("crates/api/src/auth.rs"), "{diff_screen}");

    // Full result overlay
    app.overlay = Overlay::FullResult {
        run_id: "20261122-103000-api-r2".into(),
        title: "接口鉴权".into(),
        content: "完整结论标题\n\n第一段详细说明。\n第二段验证结果。".into(),
        scroll: 0,
    };
    let result_screen = render_to_string(&mut app, 110, 28);
    assert!(result_screen.contains("完整结论 · 接口鉴权"), "{result_screen}");
    assert!(result_screen.contains("P 分页器"), "{result_screen}");

    // Filter mode
    app.overlay = Overlay::None;
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    for c in "样式".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let filter_screen = render_to_string(&mut app, 110, 28);
    assert!(filter_screen.contains("/过滤"), "{filter_screen}");
    assert!(filter_screen.contains("移动端样式修正"), "{filter_screen}");
}

#[test]
fn snapshot_empty_state_is_minimal_and_tiny_terminal_does_not_panic() {
    let snap = AppSnapshot {
        refreshed_at: "11:00:00".to_string(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    app.tab = delegate_tui::app::ViewTab::Work;
    let empty = render_to_string(&mut app, 80, 24);
    assert!(empty.contains("当前无开放工作项"), "{empty}");
    // No decorative filler in empty detail pane
    assert!(!empty.contains("选择一个任务以查看详情"), "{empty}");

    let tiny = render_to_string(&mut app, 16, 6);
    assert!(tiny.contains("窗口过小"), "{tiny}");
}

#[test]
fn snapshot_events_tab_liveness_activity_and_dag_queue() {
    use delegate_tui::data::{parse_dag_queue_jsonl, parse_events_jsonl};
    let raw_runs = r#"
{"run":"20261123-090000-live","name":"事件流实现","state":"running","mode":"write","modelName":"neon","elapsedSeconds":180,"ageSeconds":180,"activity":{"kind":"running_command","cmd":"cargo test -p delegate","elapsedSeconds":45,"label":"在跑命令：cargo test -p delegate（45秒）"}}
{"run":"20261123-090100-warn","name":"卡住观察","state":"running","mode":"write","modelName":"sol","elapsedSeconds":900,"ageSeconds":900,"activity":{"kind":"thinking","label":"在思考（卡住提醒：已 15 分）"},"stallWarning":{"kind":"idle","seconds":900,"detail":"已 900 秒无新动作"}}
"#;
    let raw_events = r#"
{"seq":1,"at":"2026-11-23T09:00:00Z","run":"20261123-090000-live","repo":"/home/dev/demo-api","kind":"started","payload":{"name":"事件流实现","mode":"write","model":"neon"}}
{"seq":2,"at":"2026-11-23T09:05:00Z","run":"20261123-090100-warn","repo":"/home/dev/demo-api","kind":"stall_warning","payload":{"name":"卡住观察","stallKind":"idle","detail":"已 900 秒无新动作"}}
{"seq":3,"at":"2026-11-23T09:06:00Z","run":"","repo":"/home/dev/demo-api","kind":"queued","payload":{"scope":"dag","queueName":"step-2","after":["20261123-090000-live"]}}
"#;
    let raw_queue = r#"
{"name":"step-2","status":"pending","after":["20261123-090000-live"],"repo":"/home/dev/demo-api","promptFile":"/tmp/step2.md","createdAt":"2026-11-23T09:06:00Z"}
"#;
    let repo = parse_status_jsonl(Path::new("/home/dev/demo-api"), "~/demo-api", raw_runs);
    let snap = AppSnapshot {
        repos: vec![repo],
        events: parse_events_jsonl(raw_events),
        events_has_more: true,
        events_earliest_seq: Some(500),
        dag_queue: parse_dag_queue_jsonl(raw_queue),
        refreshed_at: "09:06:10".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);

    // Work tab ('2'): shows full liveness badges ("跑命令", "卡住警"), detail "正在做什么", and DAG queue section
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let runs_screen = render_to_string(&mut app, 140, 32);
    assert!(runs_screen.contains("跑命令"), "{runs_screen}");
    assert!(runs_screen.contains("卡住警"), "{runs_screen}");
    assert!(runs_screen.contains("正在做什么"), "{runs_screen}");
    assert!(runs_screen.contains("续派队列 1 条"), "{runs_screen}");
    assert!(runs_screen.contains("step-2"), "{runs_screen}");
    assert!(runs_screen.contains("4 事件"), "{runs_screen}");

    // Press '4' to switch to Events tab (and verify tail-window hint line!)
    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    let events_screen = render_to_string(&mut app, 140, 32);
    assert!(events_screen.contains("事件时间线 (显示 3 条 · 跟随最新)"), "{events_screen}");
    assert!(events_screen.contains("#1"), "{events_screen}");
    assert!(events_screen.contains("卡警"), "{events_screen}");
    assert!(events_screen.contains("step-2"), "{events_screen}");
    assert!(events_screen.contains("事件 #3"), "{events_screen}");
    assert!(
        events_screen.contains("更早的事件：delegate events --since 300"),
        "tail window hint missing:\n{events_screen}"
    );
}

#[test]
fn snapshot_review_states_and_review_events() {
    use delegate_tui::data::parse_events_jsonl;
    let raw_runs = r#"
{"run":"20261123-100000-r-ing","name":"审中任务","state":"running","mode":"write","modelName":"neon","elapsedSeconds":60,"ageSeconds":60,"review":{"status":"reviewing","round":1,"reworkRounds":0}}
{"run":"20261123-100100-r-rw","name":"返工任务","state":"running","mode":"write","modelName":"neon","elapsedSeconds":120,"ageSeconds":120,"review":{"status":"reworking","verdict":"REWORK","round":2,"reworkRounds":2,"needsAttention":false}}
{"run":"20261123-100200-r-pass","name":"通过任务","state":"delivered","mode":"write","modelName":"neon","elapsedSeconds":90,"ageSeconds":150,"accept":{"command":"cargo test","ok":true},"review":{"status":"done","verdict":"PASS","round":1,"reworkRounds":0}}
{"run":"20261123-100300-r-ctrl","name":"主审任务","state":"delivered","mode":"write","modelName":"neon","elapsedSeconds":100,"ageSeconds":110,"accept":{"command":"cargo test","ok":true},"review":{"status":"done","verdict":"NEEDS_CONTROLLER","round":1,"reworkRounds":0,"needsAttention":true,"upgradedBy":"controllerReviewPaths","controllerReview":{"paths":["skills/delegate/SKILL.md"],"hash":"sha256:abcdef012345"}},"sign":{"required":true,"signed":false,"valid":false,"invalidated":false,"hash":"sha256:abcdef012345","paths":["skills/delegate/SKILL.md"]}}
"#;
    let raw_events = r#"
{"seq":10,"at":"2026-11-23T10:00:00Z","run":"20261123-100000-r-ing","repo":"/home/dev/demo-api","kind":"review_started","payload":{"name":"审中任务","round":1,"incremental":false}}
{"seq":11,"at":"2026-11-23T10:01:00Z","run":"20261123-100100-r-rw","repo":"/home/dev/demo-api","kind":"review_verdict","payload":{"name":"返工任务","round":2,"verdict":"REWORK"}}
{"seq":12,"at":"2026-11-23T10:01:01Z","run":"20261123-100100-r-rw","repo":"/home/dev/demo-api","kind":"rework_sent","payload":{"name":"返工任务","round":2,"reworkRounds":2}}
{"seq":13,"at":"2026-11-23T10:03:00Z","run":"20261123-100300-r-ctrl","repo":"/home/dev/demo-api","kind":"needs_attention","payload":{"name":"主审任务","reason":"controllerReviewPaths","detail":"命中受控路径"}}
"#;
    let repo = parse_status_jsonl(Path::new("/home/dev/demo-api"), "~/demo-api", raw_runs);
    let snap = AppSnapshot {
        repos: vec![repo],
        events: parse_events_jsonl(raw_events),
        refreshed_at: "10:04:00".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);
    assert!(app.jump_to_run_by_id("20261123-100300-r-ctrl"));
    let screen = render_to_string(&mut app, 150, 34);
    assert!(screen.contains("需主审"), "{screen}");
    assert!(screen.contains("NEEDS_CONTROLLER"), "{screen}");
    assert!(screen.contains("PASS"), "{screen}");
    assert!(screen.contains("审查中"), "{screen}");
    assert!(screen.contains("返工2轮"), "{screen}");
    assert!(!screen.contains("REWORK 第2轮"), "rework must not duplicate English REWORK:\n{screen}");
    assert!(screen.contains("controllerReviewPaths"), "{screen}");
    assert!(screen.contains("sha256:abcdef012345"), "{screen}");

    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    let ev_screen = render_to_string(&mut app, 150, 34);
    assert!(ev_screen.contains("开审"), "{ev_screen}");
    assert!(ev_screen.contains("审结"), "{ev_screen}");
    assert!(ev_screen.contains("返工"), "{ev_screen}");
    assert!(ev_screen.contains("关注"), "{ev_screen}");
}

#[test]
fn snapshot_merges_and_candidates_tabs_and_events() {
    use delegate_tui::data::{parse_candidates_jsonl, parse_events_jsonl, parse_merges_jsonl};
    let raw_merges = r#"
{"mergeRun":"20261123-110000-merge","name":"merge","repo":"/home/dev/demo-api","baseHead":"1111111abcdef","head":"2222222abcdef","state":"delivered","startedAt":"2026-11-23T11:00:00Z","finishedAt":"2026-11-23T11:02:00Z","mergedCount":1,"skippedCount":1,"autoMergeCount":1,"allAutoMerge":true,"applied":false,"reportPath":"/tmp/merge-report.md","mergeAccept":{"command":"cargo test","ok":true,"skipped":false},"items":[{"run":"20261123-100000-docs","name":"docs","status":"MERGED","commit":"2222222abcdef","title":"docs: update guide","acceptOk":true,"autoMerge":true,"reason":""},{"run":"20261123-100500-conflict","name":"conflict","status":"SKIPPED","commit":"","title":"","acceptOk":null,"autoMerge":false,"reason":"语义冲突 / 冲突标记：src/lib.rs"}]}
"#;
    let raw_candidates = r#"
{"id":"r-a1b2c3d4","repo":"/home/dev/demo-api","repoName":"demo-api","title":"补齐 capabilities 缺口测试","evidence":["crates/api/src/lib.rs:42","collect#2:L15"],"suggestion":"为未覆盖的 endpoint 补单测","cost":"低（15 分钟）","briefReady":true,"briefNote":"","fingerprint":"sha256:a1b2c3d4","firstSeenAt":"2026-11-23T02:30:00Z","lastSeenAt":"2026-11-23T02:30:00Z","pickedAt":"","boardPath":"/tmp/board.md"}
"#;
    let raw_events = r#"
{"seq":20,"at":"2026-11-23T11:00:00Z","run":"20261123-110000-merge","repo":"/home/dev/demo-api","kind":"merge_started","payload":{"name":"merge","count":2}}
{"seq":21,"at":"2026-11-23T11:01:00Z","run":"20261123-110000-merge","repo":"/home/dev/demo-api","kind":"merge_item","payload":{"sourceRun":"20261123-100000-docs","status":"MERGED","autoMerge":true}}
{"seq":22,"at":"2026-11-23T11:02:00Z","run":"20261123-110000-merge","repo":"/home/dev/demo-api","kind":"merge_done","payload":{"mergedCount":1,"skippedCount":1,"autoMergeCount":1,"mergeAcceptOk":true}}
{"seq":23,"at":"2026-11-23T02:30:00Z","run":"radar-demo-api","repo":"/home/dev/demo-api","kind":"radar_done","payload":{"added":1,"total":1}}
"#;
    let snap = AppSnapshot {
        events: parse_events_jsonl(raw_events),
        merges: parse_merges_jsonl(raw_merges),
        candidates: parse_candidates_jsonl(raw_candidates),
        refreshed_at: "11:03:00".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));

    // Top bar has only the 4 tabs (no standalone Runs / Merges / Candidates tabs)
    let work_folded = render_to_string(&mut app, 148, 32);
    assert!(!work_folded.contains("3 运行"), "{work_folded}");
    assert!(!work_folded.contains("3合入"), "{work_folded}");
    assert!(!work_folded.contains("4候选"), "{work_folded}");

    // Both Radar candidates and Merges are folded inside Work (`1 工作`)
    assert!(work_folded.contains("▸ 侦察候选 1 条"), "{work_folded}");
    assert!(work_folded.contains("▸ 合入批次 1 条"), "{work_folded}");

    // Expand Radar candidates (first selectable row) -> 'p' opens radar pick modal
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let cand_screen = render_to_string(&mut app, 148, 32);
    assert!(cand_screen.contains("r-a1b2c3d4"), "{cand_screen}");
    assert!(cand_screen.contains("补齐 capabilities 缺口测试"), "{cand_screen}");
    assert!(cand_screen.contains("crates/api/src/lib.rs:42"), "{cand_screen}");
    assert!(cand_screen.contains("delegate radar pick r-a1b2c3d4"), "{cand_screen}");

    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
    let pick_modal = render_to_string(&mut app, 148, 32);
    assert!(pick_modal.contains("radar pick r-a1b2c3d4"), "{pick_modal}");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Move down to Merges fold -> Space expands it, j selects merge, 'a' opens apply --keep-commits modal
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let merges_screen = render_to_string(&mut app, 148, 32);
    assert!(merges_screen.contains("20261123-110000-merge"), "{merges_screen}");
    assert!(merges_screen.contains("可自主合入"), "{merges_screen}");
    assert!(merges_screen.contains("SKIPPED"), "{merges_screen}");
    assert!(merges_screen.contains("delegate apply --keep-commits 20261123-110000-merge"), "{merges_screen}");

    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    let apply_modal = render_to_string(&mut app, 148, 32);
    assert!(apply_modal.contains("apply --keep-commits 20261123-110000-merge"), "{apply_modal}");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Switch to Events tab ('4') and verify merge/radar event badges
    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    let ev_screen = render_to_string(&mut app, 148, 32);
    assert!(ev_screen.contains("合始"), "{ev_screen}");
    assert!(ev_screen.contains("合项"), "{ev_screen}");
    assert!(ev_screen.contains("合结"), "{ev_screen}");
    assert!(ev_screen.contains("侦察"), "{ev_screen}");
}

fn make_work_sample_app(card_path: Option<&Path>) -> App {
    use delegate_tui::data::parse_work_jsonl;

    let raw_runs = r#"
{"run":"20261123-100000-r33","name":"6.33 快修","workId":"W033","state":"running","mode":"write","modelName":"neon","elapsedSeconds":720,"ageSeconds":720,"activity":{"kind":"running_command","cmd":"scripts/verify.sh","elapsedSeconds":30,"label":"在跑命令"}}
{"run":"20261123-100500-r29","name":"导出工具","workId":"W029","state":"running","mode":"write","modelName":"sol","elapsedSeconds":180,"ageSeconds":180,"review":{"status":"reviewing","round":1,"reworkRounds":0}}
{"run":"20261123-094000-r10","name":"鉴权改动","workId":"W010","state":"delivered","mode":"write","modelName":"neon","elapsedSeconds":300,"ageSeconds":500,"changes":{"files":2,"added":50,"deleted":10},"pendingChanges":{"files":2,"added":50,"deleted":10},"accept":{"command":"cargo test","ok":true,"exitCode":0},"review":{"status":"done","verdict":"PASS","round":1,"reworkRounds":0}}
"#;
    let brief_str = card_path
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "docs/owner/directions/streaming.md".to_string());
    let raw_work = format!(
        r#"
{{"id":"D002","title":"身体流式动作","repo":"/home/dev/app","repoLabel":"app","state":"active","brief":"{brief}","owner":{{"kind":"direction","ask":"身体按意图实时生成连贯动作","recommendation":"先跑 2 天验证再定","ifUndecided":"沿用固定片段","cost":"2 天"}},"createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T01:00:00Z","stateSince":"2026-11-23T01:00:00Z","next":"work show D002"}}
{{"id":"Q18","title":"删掉旧星痕","repo":"/home/dev/app","repoLabel":"app","state":"attention","owner":{{"kind":"act","ask":"在管理页删掉两条旧星痕","recommendation":"管理员私聊通知即可","ifUndecided":"她还会以为不能看视频","cost":"2 分钟"}},"createdAt":"2026-11-23T02:00:00Z","updatedAt":"2026-11-23T02:00:00Z","stateSince":"2026-11-23T02:00:00Z","next":"work close Q18 --evidence \"所有者：已处理\""}}
{{"id":"Q20","title":"开启每日摘要","repo":"/home/dev/app","repoLabel":"app","state":"attention","owner":{{"kind":"nod","ask":"是否默认开启每日摘要？","recommendation":"建议照做，零额外成本","ifUndecided":"保持手工触发","cost":"0"}},"createdAt":"2026-11-23T02:05:00Z","updatedAt":"2026-11-23T02:05:00Z","stateSince":"2026-11-23T02:05:00Z","next":"work close Q20 --evidence \"所有者：同意\""}}
{{"id":"Q21","title":"模型路由方案","repo":"/home/dev/app","repoLabel":"app","state":"attention","brief":"{brief}","owner":{{"kind":"card","ask":"看卡权衡路由方案 A/B","recommendation":"建议选方案 A","ifUndecided":"暂用默认路由","cost":"月增 $20"}},"createdAt":"2026-11-23T02:10:00Z","updatedAt":"2026-11-23T02:10:00Z","stateSince":"2026-11-23T02:10:00Z","next":"work close Q21 --evidence \"所有者：选 A\""}}
{{"id":"Q19","title":"买官方直连 key","repo":"/home/dev/app","repoLabel":"app","state":"done","closedKind":"dropped","closeReason":"现有渠道够用，不买","owner":{{"kind":"nod","ask":"买官方直连 key？","recommendation":"不建议买","ifUndecided":"继续用现有渠道","cost":"$100/月"}},"createdAt":"2026-11-22T02:00:00Z","updatedAt":"2026-11-23T03:00:00Z","stateSince":"2026-11-23T03:00:00Z"}}
{{"id":"W010","title":"接口鉴权交付","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"attention","doneWhen":"合入并跑通鉴权回归","runs":["20261123-094000-r10"],"focus":"待合 +2f 验✓ 审PASS","next":"apply r10","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T04:00:00Z","stateSince":"2026-11-23T04:00:00Z"}}
{{"id":"W011","title":"合入后核对日志","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"verify","doneWhen":"核对生产日志无报错","followups":[{{"id":1,"kind":"note","text":"观察 10 分钟错误率","done":false}}],"focus":"待办 1 条","next":"work close W011 --evidence \"…\"","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T04:00:00Z","stateSince":"2026-11-23T04:00:00Z"}}
{{"id":"W033","title":"6.33 审计快修","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"active","doneWhen":"verify 全绿","runs":["20261123-100000-r33"],"focus":"run r33 运行中 12m","next":"wait r33","createdAt":"2026-11-23T02:00:00Z","updatedAt":"2026-11-23T05:00:00Z","stateSince":"2026-11-23T05:00:00Z"}}
{{"id":"W034","title":"6.34 分层验收","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"blocked","waitOn":["work_closed:W033"],"waitOnStatus":[{{"condition":"work_closed:W033","satisfied":false,"detail":"等 W033 关闭（当前 active）","pointer":"delegate work show W033"}}],"focus":"等 W033 关闭","next":"work show W034","createdAt":"2026-11-23T02:10:00Z","updatedAt":"2026-11-23T05:00:00Z","stateSince":"2026-11-23T05:00:00Z"}}
{{"id":"W035","title":"6.35 预合并与快进 apply","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"blocked","waitOn":["work_closed:W034","owner:Q20"],"waitOnStatus":[{{"condition":"work_closed:W034","satisfied":false,"detail":"等 W034 关闭（当前 blocked）","pointer":"delegate work show W034"}},{{"condition":"owner:Q20","satisfied":false,"detail":"等所有者 Q20","pointer":"delegate work show Q20"}}],"focus":"等 W034 关闭","next":"work show W035","createdAt":"2026-11-23T02:20:00Z","updatedAt":"2026-11-23T05:00:00Z","stateSince":"2026-11-23T05:00:00Z"}}
{{"id":"W029","title":"导出工具基础层","repo":"/home/dev/app","repoLabel":"app","state":"active","runs":["20261123-100500-r29"],"focus":"run r29 运行中","next":"wait r29","createdAt":"2026-11-23T02:00:00Z","updatedAt":"2026-11-23T05:00:00Z","stateSince":"2026-11-23T05:00:00Z"}}
{{"id":"W031","title":"无损搬家上层流程","repo":"/home/dev/app","repoLabel":"app","state":"blocked","waitOn":["run_applied:20261123-100500-r29"],"waitOnStatus":[{{"condition":"run_applied:20261123-100500-r29","satisfied":false,"detail":"等 r29 合入","pointer":"delegate show 20261123-100500-r29"}}],"focus":"等 r29 合入","next":"work show W031","createdAt":"2026-11-23T02:30:00Z","updatedAt":"2026-11-23T05:00:00Z","stateSince":"2026-11-23T05:00:00Z"}}
{{"id":"W040","title":"清理旧兼容列","repo":"/home/dev/app","repoLabel":"app","state":"ready","focus":"可派发 2h","next":"start --work W040 \"…\"","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T01:00:00Z","stateSince":"2026-11-23T01:00:00Z"}}
{{"id":"W041","title":"跟进所有者问题","repo":"/home/dev/app","repoLabel":"app","state":"blocked","waitOn":["owner:Q12"],"waitOnStatus":[{{"condition":"owner:Q12","satisfied":false,"detail":"等所有者 Q12","pointer":"delegate work show Q12"}}],"focus":"等所有者 Q12","next":"work show W041","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T01:00:00Z","stateSince":"2026-11-23T01:00:00Z"}}
{{"id":"W042","title":"夜间压测计划","repo":"/home/dev/app","repoLabel":"app","state":"deferred","deferReason":"等低峰窗口","deferUntil":"2026-11-24T00:00:00Z","focus":"暂缓至 2026-11-24","next":"work show W042","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T01:00:00Z","stateSince":"2026-11-23T01:00:00Z"}}
{{"id":"W001","title":"今天完成的基础重构","repo":"/home/dev/app","repoLabel":"app","state":"done","closedKind":"closed","closeEvidence":"abc1234 测试全绿","createdAt":"2026-11-23T00:30:00Z","updatedAt":"2026-11-23T04:00:00Z","stateSince":"2026-11-23T04:00:00Z"}}
"#,
        brief = brief_str
    );

    let repo = parse_status_jsonl(Path::new("/home/dev/demo-api"), "~/demo-api", raw_runs);
    let snap = AppSnapshot {
        repos: vec![repo],
        work: parse_work_jsonl(&raw_work),
        today_ymd: "2026-11-23".to_string(),
        refreshed_at: "10:15:00".to_string(),
        ..AppSnapshot::default()
    };
    App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5)
}

#[test]
fn work_view_renders_grouping_dependency_chains_live_status_at_120_80_50_and_empty() {
    use delegate_tui::app::ViewTab;

    let mut app = make_work_sample_app(None);
    // Default view is Overview (`1 总览`); press `2` to enter Work (`2 工作`)
    assert_eq!(app.tab, ViewTab::Overview);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);

    // 1. Wide 160 columns: unified 4-tab top bar, fixed pulse right side, 54:46 dual-pane
    let s160 = render_to_string(&mut app, 160, 38);
    let top160 = s160.lines().next().unwrap_or("");
    assert!(top160.contains("1 总览") && top160.contains("2 工作") && top160.contains("3 额度") && top160.contains("4 事件"), "{top160}");
    assert!(!top160.contains("3 运行"), "{top160}");
    assert!(!top160.trim_end().ends_with('·'), "top bar must not leave trailing separator: {top160}");
    assert!(top160.contains("等你 4"), "{top160}");
    assert!(s160.contains("工作表 (推进 13"), "{s160}");
    assert!(s160.contains("今日完成 1 / 共 1"), "{s160}");
    assert!(s160.contains("定时/暂缓 1"), "{s160}");

    // Owner items pinned at top in 动手 -> 点头 -> 看卡 -> 方向 order (search inside Work table body, after alert strip)
    let work_body = &s160[s160.find("◆ 待你拍板 4 条").expect("owner group")..];
    let pos_q18 = work_body.find("Q18").expect("Q18");
    let pos_q20 = work_body.find("Q20").expect("Q20");
    let pos_q21 = work_body.find("Q21").expect("Q21");
    let pos_d002 = work_body.find("D002").expect("D002");
    assert!(pos_q18 < pos_q20 && pos_q20 < pos_q21 && pos_q21 < pos_d002, "{s160}");

    // Group order: 待你拍板 -> 需处理 -> 推进中 -> 就绪 -> 依赖等待 -> 暂缓折叠 -> 已完成折叠
    let pos_owner = s160.find("◆ 待你拍板 4 条").expect("owner group");
    let pos_need = s160.find("▾ 需处理 (2)").expect("need group");
    let pos_prog = s160.find("▾ 推进中 (2 · 阻下游 3)").expect("prog group with downstream");
    let pos_ready = s160.find("▾ 就绪 (1)").expect("ready group");
    let pos_wait = s160.find("▾ 依赖等待 (1)").expect("wait group");
    let pos_defer = s160.find("▸ 暂缓 1 条").expect("defer fold");
    let pos_done_fold = s160.find("▸ 已完成 1 条").expect("done fold");
    assert!(
        pos_owner < pos_need
            && pos_need < pos_prog
            && pos_prog < pos_ready
            && pos_ready < pos_wait
            && pos_wait < pos_defer
            && pos_defer < pos_done_fold,
        "{s160}"
    );
    // Done and deferred items are folded by default
    assert!(!s160.contains("今天完成的基础重构"), "{s160}");
    assert!(!s160.contains("夜间压测计划"), "{s160}");

    // Dependency chain indentation: W033 -> W034 -> W035 (+1) and W029 -> W031
    assert!(s160.contains("└─   ◌ W034") || s160.contains("└─ ◌ W034"), "{s160}");
    assert!(s160.contains("└─   ◌ W035") || s160.contains("└─ ◌ W035"), "{s160}");
    assert!(s160.contains("+1"), "{s160}");
    assert!(s160.contains("└─   ◌ W031") || s160.contains("└─ ◌ W031"), "{s160}");

    // Dual-pane right side renders selected Q18 card automatically
    assert!(s160.contains("工作卡 · Q18"), "{s160}");
    assert!(s160.contains("主控建议：管理员私聊通知即可"), "{s160}");

    // Live run one-liners in 180-wide layout
    let s180 = render_to_string(&mut app, 180, 38);
    assert!(s180.contains("运行中 12 分钟 · 在跑验收") || s180.contains("在跑验收") || s180.contains("跑命令"), "{s180}");
    assert!(s180.contains("审查中"), "{s180}");
    assert!(s180.contains("待合入 · 验收✓ 审查 PASS") || s180.contains("待合入"), "{s180}");
    assert!(s180.contains("等 W033 关闭"), "{s180}");
    assert!(s180.contains("等所有者 Q12"), "{s180}");

    // 2. 80 columns (< 110 narrow: full-width single pane tree, unified top bar)
    let s80 = render_to_string(&mut app, 80, 36);
    assert_lines_fit_width(&s80, 80);
    let top80 = s80.lines().next().unwrap_or("");
    assert!(top80.contains("1总览") && top80.contains("2工作"), "{top80}");
    assert!(s80.contains("W034"), "{s80}");
    assert!(s80.contains("+1"), "{s80}");

    // 3. 50 columns (mobile/compact layout: 2-line items, compact ↳ prefix)
    let s50 = render_to_string(&mut app, 50, 52);
    assert_lines_fit_width(&s50, 50);
    assert!(s50.contains("工作表 (推进 13"), "{s50}");
    assert!(s50.contains("↳ ◌ W034"), "{s50}");
    assert!(s50.contains(" ↳ ◌ W035"), "{s50}");
    assert!(s50.contains("等待 +1"), "{s50}");

    // 4. Dropped filter ('x' key) surfaces Q19
    app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    let s_drop = render_to_string(&mut app, 100, 20);
    assert!(s_drop.contains("已否 (1)"), "{s_drop}");
    assert!(s_drop.contains("Q19"), "{s_drop}");
    assert!(s_drop.contains("现有渠道够用"), "{s_drop}");
    // Clear filter with Esc
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // 5. Empty worktable
    let empty_snap = AppSnapshot {
        refreshed_at: "11:00:00".into(),
        ..AppSnapshot::default()
    };
    let mut empty_app = App::new(empty_snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    empty_app.tab = ViewTab::Work;
    let s_empty = render_to_string(&mut empty_app, 120, 20);
    assert!(s_empty.contains("当前无开放工作项"), "{s_empty}");
    assert!(s_empty.contains("等你 0"), "{s_empty}");
}

#[test]
fn work_card_markdown_rendering_and_bidirectional_run_linkage() {
    use delegate_tui::app::ViewTab;

    // Create a temporary owner direction card markdown file
    let tmp = std::env::temp_dir().join(format!(
        "delegate-tui-card-test-{}.md",
        std::process::id()
    ));
    std::fs::write(
        &tmp,
        "# Q21 路由方案权衡\n\n**方案 A** 延迟低，见 [`router.rs`](file:///tmp/router.rs)。\n\n- 成本可控\n",
    )
    .unwrap();

    let mut app = make_work_sample_app(Some(&tmp));
    assert_eq!(app.tab, ViewTab::Overview);
    // Jump directly to W010's run sub-row -> switches to Work, expands W010 and shows run review card with `[W010]` in right pane!
    assert!(app.jump_to_run_by_id("20261123-094000-r10"));
    assert_eq!(app.tab, ViewTab::Work);
    let runs_screen = render_to_string(&mut app, 140, 32);
    assert!(runs_screen.contains("[W010]"), "{runs_screen}");
    assert!(runs_screen.contains("工作项:"), "{runs_screen}");

    // Press 'w' on RunSub -> jumps back to parent WorkItem W010!
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);
    assert_eq!(app.selected_work_item().map(|w| w.id.as_str()), Some("W010"));

    // Press 't' on WorkItem W010 -> jumps to its RunSub again!
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);
    assert_eq!(
        app.snapshot.work_id_for_run(app.selected_run().unwrap()).as_deref(),
        Some("W010")
    );

    // Jump to owner card item Q21 -> in wide 140x30 right pane shows Markdown card immediately,
    // and in narrow 100x30 pressing Enter opens L2 Work Card overlay cleanly!
    assert!(app.jump_to_work_id("Q21"));
    let wide_card = render_to_string(&mut app, 140, 30);
    assert!(wide_card.contains("工作卡 · Q21"), "{wide_card}");
    assert!(wide_card.contains("主控建议：建议选方案 A"), "{wide_card}");
    assert!(wide_card.contains("方案 A"), "{wide_card}");
    assert!(!wide_card.contains("**"), "raw markdown bold leaked: {wide_card}");

    // Draw narrow first so app knows viewport < 110, then Enter opens L2 Work Card overlay
    let _ = render_to_string(&mut app, 100, 30);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let card_screen = render_to_string(&mut app, 100, 30);
    assert!(card_screen.contains("工作卡 · Q21"), "{card_screen}");
    assert!(card_screen.contains("主控建议：建议选方案 A"), "{card_screen}");
    assert!(card_screen.contains("不定会怎样：暂用默认路由"), "{card_screen}");
    assert!(card_screen.contains("成本：月增 $20"), "{card_screen}");
    assert!(card_screen.contains("Q21 路由方案权衡"), "{card_screen}");
    assert!(card_screen.contains("方案 A"), "{card_screen}");
    assert!(card_screen.contains("router.rs"), "{card_screen}");
    assert!(!card_screen.contains("**"), "raw markdown bold leaked: {card_screen}");
    assert!(!card_screen.contains("file:///"), "raw markdown link leaked: {card_screen}");

    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn premerge_status_renders_in_run_rows_detail_and_work_live_column() {
    use delegate_tui::data::parse_work_jsonl;

    let raw_runs = [
        r#"{"run":"20261123-100001-ready","name":"ready-task","state":"delivered","mode":"write","model":"p/write","ageSeconds":40,"elapsedSeconds":20,"changes":{"files":2,"added":10,"deleted":2},"accept":{"ok":true,"command":"cargo test"},"premerge":{"status":"ready","baseHead":"abcdef1234567890","baseShort":"abcdef1","changedCount":2},"workId":"W101"}"#,
        r#"{"run":"20261123-100002-running","name":"merging-task","state":"delivered","mode":"write","model":"p/write","ageSeconds":30,"elapsedSeconds":15,"changes":{"files":1,"added":5,"deleted":1},"accept":{"ok":true,"command":"cargo test"},"premerge":{"status":"running","baseHead":"abcdef1234567890","baseShort":"abcdef1"},"workId":"W102"}"#,
        r#"{"run":"20261123-100003-stale","name":"stale-task","state":"delivered","mode":"write","model":"p/write","ageSeconds":20,"elapsedSeconds":10,"changes":{"files":1,"added":3,"deleted":0},"accept":{"ok":true,"command":"cargo test"},"premerge":{"status":"stale","baseHead":"1111111234567890","baseShort":"1111111"},"workId":"W103"}"#,
        r#"{"run":"20261123-100004-conf","name":"conflict-task","state":"delivered","mode":"write","model":"p/write","ageSeconds":10,"elapsedSeconds":8,"changes":{"files":1,"added":4,"deleted":2},"accept":{"ok":true,"command":"cargo test"},"premerge":{"status":"conflict","baseHead":"abcdef1234567890","baseShort":"abcdef1","conflicts":["src/lib.rs"],"conflictCount":1,"log":"/tmp/run/premerge.log"},"workId":"W104"}"#,
    ]
    .join("\n");

    let repo = parse_status_jsonl(Path::new("/home/dev/demo-api"), "demo-api", &raw_runs);
    let raw_work = [
        r#"{"id":"W101","title":"Fast forward ready","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"attention","runs":["20261123-100001-ready"],"focus":"待合入","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T02:00:00Z"}"#,
        r#"{"id":"W102","title":"Premerge running","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"attention","runs":["20261123-100002-running"],"focus":"待合入","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T02:00:00Z"}"#,
        r#"{"id":"W103","title":"Main advanced","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"attention","runs":["20261123-100003-stale"],"focus":"待合入","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T02:00:00Z"}"#,
        r#"{"id":"W104","title":"Premerge conflict","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"attention","runs":["20261123-100004-conf"],"focus":"待合入","createdAt":"2026-11-23T01:00:00Z","updatedAt":"2026-11-23T02:00:00Z"}"#,
    ]
    .join("\n");
    let work = parse_work_jsonl(&raw_work);

    let snap = AppSnapshot {
        repos: vec![repo],
        work,
        refreshed_at: "12:00:00".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);

    // 1. Default Work view shows live premerge status for every linked work item
    let work_screen = render_to_string(&mut app, 190, 28);
    assert!(work_screen.contains("快进 ✓（基于 abcdef1）") || work_screen.contains("快进 ✓"), "{work_screen}");
    assert!(work_screen.contains("预合并中"), "{work_screen}");
    assert!(work_screen.contains("快进 ✗ 主干已前进") || work_screen.contains("快进 ✗"), "{work_screen}");
    assert!(work_screen.contains("预合并冲突：src/lib.rs") || work_screen.contains("预合并冲突"), "{work_screen}");

    // 2. Expanding all work items and selecting W104's conflict run sub-row renders premerge tags + full detail + log
    for wid in ["W101", "W102", "W103", "W104"] {
        app.work_item_expanded.insert(wid.to_string(), true);
    }
    assert!(app.jump_to_run_by_id("20261123-100004-conf"));
    let runs_screen = render_to_string(&mut app, 190, 30);
    assert!(runs_screen.contains("快进✓ abcdef1") || runs_screen.contains("快进✓ abcd"), "{runs_screen}");
    assert!(runs_screen.contains("预合并中"), "{runs_screen}");
    assert!(runs_screen.contains("快进✗ 主干已前进") || runs_screen.contains("快进✗ 主干"), "{runs_screen}");
    assert!(runs_screen.contains("预合并冲突:src/lib.rs") || runs_screen.contains("预合并冲突：src/lib.rs"), "{runs_screen}");
    assert!(runs_screen.contains("预合并: 预合并冲突：src/lib.rs"), "{runs_screen}");
    assert!(runs_screen.contains("/tmp/run/premerge.log"), "{runs_screen}");
}

#[test]
fn snapshot_accounts_tab_active_marker_and_inplace_confirm_modal() {
    use delegate_tui::app::{AppAction, ViewTab};
    use delegate_tui::data::parse_agy_accounts_json;

    let raw_accounts = r#"{
        "root": "/tmp/fake-home/.config/delegate/agy-accounts",
        "active": "alice",
        "liveEmail": "alice@example.test",
        "liveDrifted": false,
        "runningAgy": [
            {"pid": 4242, "run": "20261124-030000-demo", "cmdline": "agy --model gemini-4-neon"}
        ],
        "accounts": [
            {
                "id": "alice",
                "email": "alice@example.test",
                "label": "primary",
                "active": true,
                "addedAt": "2026-11-23T01:00:00Z",
                "lastUsedAt": "2026-11-24T02:30:00Z",
                "lastSyncedAt": "2026-11-24T02:30:00Z",
                "tokenExpiresAt": "2026-11-24T03:30:00Z",
                "files": ["oauth_creds.json", "google_accounts.json", "jetski-standalone-oauth-token"],
                "fileCount": 3,
                "source": "import-agy-swap"
            },
            {
                "id": "bob",
                "email": "bob@example.test",
                "label": "backup",
                "active": false,
                "addedAt": "2026-11-23T02:00:00Z",
                "lastUsedAt": "2026-11-23T18:15:00Z",
                "lastSyncedAt": "2026-11-23T18:15:00Z",
                "tokenExpiresAt": "",
                "files": ["oauth_creds.json", "google_accounts.json"],
                "fileCount": 2,
                "source": "login"
            }
        ]
    }"#;
    let agy_accounts = parse_agy_accounts_json(raw_accounts);
    assert_eq!(agy_accounts.accounts.len(), 2);
    assert_eq!(agy_accounts.running_agy.len(), 1);

    let snap = AppSnapshot {
        agy_accounts,
        refreshed_at: "03:40:00".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);

    // Press '3' to open Quota tab (merged Accounts + Analytics)
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);
    let screen = render_to_string(&mut app, 140, 34);
    assert!(screen.contains("3 额度"), "{screen}");
    assert!(screen.contains("账号与额度 · 委派:固定ali… · 主控:ali…"), "{screen}");
    assert!(screen.contains("★ 固定"), "{screen}");
    assert!(screen.contains("闲置"), "{screen}");
    assert!(screen.contains("[主控]"), "{screen}");
    assert!(!screen.contains("备用") && !screen.contains("实盘") && !screen.contains("本机手动默认"), "{screen}");
    // Default masked display: 3-char prefix + `…`, no email column, one-line proc without cmdline
    assert!(screen.contains("ali…"), "{screen}");
    assert!(screen.contains("bob"), "{screen}");
    assert!(!screen.contains("alice@example.test"), "email hidden by default:\n{screen}");
    assert!(!screen.contains("bob@example.test"), "email hidden by default:\n{screen}");
    assert!(screen.contains("在跑 agy 进程 (1)"), "{screen}");
    assert!(screen.contains("4242 · demo"), "{screen}");
    assert!(!screen.contains("pid=4242"), "old pid= format should be replaced:\n{screen}");
    assert!(screen.contains("i 显隐全称") || screen.contains("i 全称"), "bottom bar should advertise `i`:\n{screen}");

    // Move selection down to 'bob': Enter MUST NOT open switch modal (advisory-only design; only 'u' opens it)
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.selected_account_item().map(|a| a.id.as_str()), Some("bob"));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None, "Enter on 4 额度 must NOT trigger account switch modal");

    // Press 'u' to open in-place confirmation modal
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    let modal_screen = render_to_string(&mut app, 130, 30);
    assert!(modal_screen.contains("确认切换委派账号（不影响主控）"), "{modal_screen}");
    assert!(modal_screen.contains("bob (bob@example.test)"), "{modal_screen}");
    assert!(modal_screen.contains("1 个在跑 agy 进程"), "{modal_screen}");
    assert!(modal_screen.contains("继续用原账号"), "{modal_screen}");
    assert!(modal_screen.contains("Enter/y 确认切换"), "{modal_screen}");

    // Cancel with 'n'
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);

    // Open with 'u' and confirm with 'y' -> emits SwitchAgyAccount("bob")
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    let act = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(act, AppAction::SwitchAgyAccount("bob".to_string()));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(app.switching_account.as_deref(), Some("bob"));
}

#[test]
fn snapshot_accounts_tab_shows_5h_7d_usage_and_manual_quota_estimates() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_agy_accounts_json;

    let raw_accounts = r#"{
        "root": "/tmp/fake-home/.config/delegate/agy-accounts",
        "active": "work",
        "liveEmail": "work@example.test",
        "liveDrifted": false,
        "runningAgy": [],
        "accounts": [
            {
                "id": "work",
                "email": "work@example.test",
                "label": "",
                "active": true,
                "addedAt": "2026-11-20T01:00:00Z",
                "lastUsedAt": "2026-11-24T03:50:00Z",
                "lastSyncedAt": "2026-11-24T03:50:00Z",
                "tokenExpiresAt": "",
                "files": ["oauth_creds.json"],
                "fileCount": 1,
                "source": "login",
                "usage": {
                    "fiveHour": {
                        "input": 500000,
                        "output": 100000,
                        "cacheRead": 14400000,
                        "total": 15000000,
                        "author": {"total": 12000000},
                        "reviewer": {"total": 3000000},
                        "rounds": 4,
                        "runs": 2,
                        "liveCounted": 0,
                        "uncountedRunning": 1
                    },
                    "sevenDay": {
                        "input": 2000000,
                        "output": 500000,
                        "cacheRead": 47500000,
                        "total": 50000000,
                        "author": {"total": 40000000},
                        "reviewer": {"total": 10000000},
                        "rounds": 12,
                        "runs": 6,
                        "liveCounted": 0,
                        "uncountedRunning": 1
                    }
                },
                "quotaNote": {
                    "weekly": 95.41,
                    "weeklyAt": "2026-11-24T03:40:00Z",
                    "fiveHour": 85.10,
                    "fiveHourAt": "2026-11-24T03:40:00Z"
                },
                "quotaEstimate": {
                    "weekly": {
                        "status": "safe",
                        "remainingPct": 95.41,
                        "basis": "24h",
                        "source": "real"
                    },
                    "fiveHour": {
                        "status": "insufficient",
                        "reason": "too_early",
                        "elapsedMinutes": 27,
                        "remainingPct": 90.0,
                        "source": "real"
                    }
                }
            }
        ]
    }"#;
    let agy_accounts = parse_agy_accounts_json(raw_accounts);
    let snap = AppSnapshot {
        agy_accounts,
        refreshed_at: "04:00:00".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);

    let screen = render_to_string(&mut app, 150, 38);
    assert!(screen.contains("周剩") && screen.contains("5h剩"), "{screen}");
    assert!(screen.contains("15.0M"), "{screen}");
    assert!(screen.contains("近 5 小时: 输入 500.0K"), "{screen}");
    assert!(screen.contains("运行中未计 1"), "{screen}");
    assert!(screen.contains("近 7 天: 输入 2.0M"), "{screen}");
    assert!(screen.contains("本周剩余 95.41%"), "{screen}");
    assert!(screen.contains("5 小时剩余 85.1%"), "{screen}");
    assert!(screen.contains("刚重置 27 分钟（剩 90%），数据不足暂不外推"), "{screen}");
    assert!(screen.contains("按近 24 小时额度变化，本周额度在重置前用不完"), "{screen}");
    assert!(!screen.contains("不自动换号") || screen.contains("只提醒不自动换号"), "{screen}");
    assert!(!screen.contains("不调外部额度接口"), "{screen}");
    assert!(!screen.contains("每 1%"), "{screen}");
    assert!(!screen.contains("推算"), "{screen}");
}

fn make_rich_quota_and_charts_app() -> App {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-24T10:50:00Z",
        "seq": 88,
        "repos": [
            {
                "path": "/home/dev/demo-api",
                "runsDir": "/home/dev/demo-api/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261124-102000-auth-fix",
                        "name": "鉴权修复",
                        "state": "delivered",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 420,
                        "ageSeconds": 600
                    },
                    {
                        "run": "20261124-104000-worker",
                        "name": "并发队列优化",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 240,
                        "ageSeconds": 240
                    }
                ],
                "cleanedNotes": []
            }
        ],
        "events": [],
        "lane": {
            "maxHeavy": 6,
            "heavyJobs": 94,
            "threads": 96,
            "budget": 94,
            "pool": {"target": 88, "total": 88, "free": 56, "borrowed": 32, "leases": [{"rank": 1, "used": 32, "share": 88}]},
            "local": [{"label": "demo-api: cargo test", "since": "2026-11-24T10:45:00Z", "running": true, "rank": 1, "used": 32, "share": 88}],
            "remote": []
        },
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "agyAccounts": {
            "root": "/home/dev/.config/delegate/agy-accounts",
            "active": "alpha",
            "liveEmail": "alpha@example.test",
            "liveDrifted": false,
            "quotaUpdatedAt": "2026-11-24T10:47:00Z",
            "quotaAgeSeconds": 180,
            "runningAgy": [
                {"pid": 9102, "run": "20261124-104000-worker", "cmdline": "agy --model gemini-4-neon"}
            ],
            "accounts": [
                {
                    "id": "alpha",
                    "email": "alpha@example.test",
                    "label": "主力",
                    "active": true,
                    "addedAt": "2026-11-18T01:00:00Z",
                    "lastUsedAt": "2026-11-24T10:40:00Z",
                    "lastSyncedAt": "2026-11-24T10:47:00Z",
                    "tokenExpiresAt": "2026-11-24T11:40:00Z",
                    "files": ["oauth_creds.json", "google_accounts.json", "jetski-standalone-oauth-token"],
                    "fileCount": 3,
                    "source": "login",
                    "quota": {
                        "fetchedAt": "2026-11-24T10:47:00Z",
                        "fetchedEpoch": 1795488420,
                        "ageSeconds": 180,
                        "ok": true,
                        "entries": [
                            {
                                "pool": "Gemini Models",
                                "window": "fiveHour",
                                "windowLabel": "Five Hour Limit Remaining",
                                "remainingPct": 82.0,
                                "resetAt": "2026-11-24T14:50:00Z",
                                "resetInSeconds": 14400
                            },
                            {
                                "pool": "Gemini Models",
                                "window": "weekly",
                                "windowLabel": "Weekly Limit Remaining",
                                "remainingPct": 91.0,
                                "resetAt": "2026-11-30T20:09:03Z",
                                "resetInSeconds": 551943
                            },
                            {
                                "pool": "Claude and GPT models",
                                "window": "fiveHour",
                                "windowLabel": "Five Hour Limit Remaining",
                                "remainingPct": 44.0,
                                "resetAt": "2026-11-24T13:20:00Z",
                                "resetInSeconds": 9000
                            },
                            {
                                "pool": "Claude and GPT models",
                                "window": "weekly",
                                "windowLabel": "Weekly Limit Remaining",
                                "remainingPct": 76.0,
                                "resetAt": "2026-11-30T20:09:03Z",
                                "resetInSeconds": 551943
                            }
                        ],
                        "unknownLines": ["Preview Tier: experimental pool active"]
                    },
                    "usage": {
                        "oneHour": {"input": 300000, "output": 80000, "cacheRead": 2120000, "total": 2500000, "author": {"total": 2000000}, "reviewer": {"total": 500000}, "rounds": 3, "runs": 2},
                        "fiveHour": {"input": 1200000, "output": 300000, "cacheRead": 10500000, "total": 12000000, "author": {"total": 9600000}, "reviewer": {"total": 2400000}, "rounds": 9, "runs": 5},
                        "sevenDay": {"input": 4800000, "output": 1200000, "cacheRead": 48000000, "total": 54000000, "author": {"total": 42000000}, "reviewer": {"total": 12000000}, "rounds": 36, "runs": 18},
                        "hourly24h": [0, 0, 400000, 900000, 1200000, 800000, 300000, 0, 200000, 600000, 1500000, 2200000, 3100000, 2800000, 1900000, 1400000, 2600000, 3800000, 2900000, 1800000, 2100000, 2400000, 3200000, 2500000]
                    },
                    "quotaNote": {
                        "weekly": 95.0,
                        "weeklyAt": "2026-11-23T08:00:00Z",
                        "fiveHour": 90.0,
                        "fiveHourAt": "2026-11-23T08:00:00Z"
                    },
                    "quotaEstimate": {
                        "fiveHour": {
                            "status": "safe",
                            "remainingPct": 44.0,
                            "source": "real",
                            "basis": "30m",
                            "runningCount": 1,
                            "pool": "Claude and GPT models"
                        },
                        "weekly": {
                            "status": "safe",
                            "remainingPct": 91.0,
                            "source": "real",
                            "basis": "24h",
                            "runningCount": 1,
                            "pool": "Gemini Models"
                        }
                    }
                },
                {
                    "id": "beta",
                    "email": "beta@example.test",
                    "label": "备用",
                    "active": false,
                    "addedAt": "2026-11-19T02:00:00Z",
                    "lastUsedAt": "2026-11-23T19:20:00Z",
                    "lastSyncedAt": "2026-11-24T10:47:00Z",
                    "tokenExpiresAt": "2026-11-24T12:00:00Z",
                    "files": ["oauth_creds.json", "google_accounts.json"],
                    "fileCount": 2,
                    "source": "import-agy-swap",
                    "quota": {
                        "fetchedAt": "2026-11-24T10:47:00Z",
                        "fetchedEpoch": 1795488420,
                        "ageSeconds": 180,
                        "ok": true,
                        "entries": [
                            {
                                "pool": "Gemini Models",
                                "window": "fiveHour",
                                "windowLabel": "Five Hour Limit Remaining",
                                "remainingPct": 100.0,
                                "resetAt": "2026-11-24T15:47:00Z",
                                "resetInSeconds": 18000
                            },
                            {
                                "pool": "Gemini Models",
                                "window": "weekly",
                                "windowLabel": "Weekly Limit Remaining",
                                "remainingPct": 98.0,
                                "resetAt": "2026-12-01T00:00:00Z",
                                "resetInSeconds": 565800
                            }
                        ],
                        "unknownLines": []
                    },
                    "usage": {
                        "oneHour": {"input": 0, "output": 0, "cacheRead": 0, "total": 0, "author": {"total": 0}, "reviewer": {"total": 0}},
                        "fiveHour": {"input": 100000, "output": 20000, "cacheRead": 680000, "total": 800000, "author": {"total": 800000}, "reviewer": {"total": 0}},
                        "sevenDay": {"input": 600000, "output": 150000, "cacheRead": 5450000, "total": 6200000, "author": {"total": 5000000}, "reviewer": {"total": 1200000}},
                        "hourly24h": [0, 0, 0, 0, 500000, 900000, 600000, 0, 0, 0, 0, 0, 0, 400000, 1200000, 0, 0, 0, 0, 0, 500000, 300000, 0, 0]
                    }
                }
            ]
        },
        "analytics": {
            "hourly24h": {
                "total": [0, 0, 400000, 900000, 1700000, 1700000, 900000, 0, 200000, 600000, 1500000, 2200000, 3100000, 3200000, 3100000, 1400000, 2600000, 3800000, 2900000, 1800000, 2600000, 2700000, 3200000, 2500000],
                "byAccount": {
                    "alpha": [0, 0, 400000, 900000, 1200000, 800000, 300000, 0, 200000, 600000, 1500000, 2200000, 3100000, 2800000, 1900000, 1400000, 2600000, 3800000, 2900000, 1800000, 2100000, 2400000, 3200000, 2500000],
                    "beta": [0, 0, 0, 0, 500000, 900000, 600000, 0, 0, 0, 0, 0, 0, 400000, 1200000, 0, 0, 0, 0, 0, 500000, 300000, 0, 0]
                }
            },
            "byPurpose": {
                "write": 36500000,
                "review": 13200000,
                "rework": 7800000,
                "readOnly": 2700000
            },
            "byModel": [
                {"model": "gemini-4-neon", "tokens": 41200000},
                {"model": "claude-sonnet-4", "tokens": 14600000},
                {"model": "sol", "tokens": 4400000}
            ],
            "daily7d": [
                {"ymd": "2026-11-18", "date": "11-18", "mergedCount": 3, "medianMergeSecs": 1320, "avgMergeSecs": 1400, "totalChains": 4, "firstRoundPass": 3, "firstRoundPassPct": 75},
                {"ymd": "2026-11-19", "date": "11-19", "mergedCount": 4, "medianMergeSecs": 1140, "avgMergeSecs": 1200, "totalChains": 5, "firstRoundPass": 4, "firstRoundPassPct": 80},
                {"ymd": "2026-11-20", "date": "11-20", "mergedCount": 3, "medianMergeSecs": 900, "avgMergeSecs": 960, "totalChains": 3, "firstRoundPass": 3, "firstRoundPassPct": 100},
                {"ymd": "2026-11-21", "date": "11-21", "mergedCount": 2, "medianMergeSecs": 1500, "avgMergeSecs": 1560, "totalChains": 3, "firstRoundPass": 2, "firstRoundPassPct": 67},
                {"ymd": "2026-11-22", "date": "11-22", "mergedCount": 4, "medianMergeSecs": 960, "avgMergeSecs": 1020, "totalChains": 4, "firstRoundPass": 3, "firstRoundPassPct": 75},
                {"ymd": "2026-11-23", "date": "11-23", "mergedCount": 5, "medianMergeSecs": 1080, "avgMergeSecs": 1120, "totalChains": 5, "firstRoundPass": 4, "firstRoundPassPct": 80},
                {"ymd": "2026-11-24", "date": "11-24", "mergedCount": 3, "medianMergeSecs": 840, "avgMergeSecs": 900, "totalChains": 3, "firstRoundPass": 3, "firstRoundPassPct": 100}
            ]
        }
    }"#;
    let mut snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    snap.host_load = Some(HostLoad {
        load1_tenths: 14,
        load5_tenths: 12,
        load15_tenths: 10,
        mem_used_tenths_gib: Some(210),
        mem_total_tenths_gib: Some(640),
    });
    snap.refreshed_at = "10:50:00".to_string();
    App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5)
}

fn assert_lines_fit_width(screen: &str, max_width: usize) {
    for (idx, line) in screen.lines().enumerate() {
        let w = display_width(line);
        assert!(
            w <= max_width,
            "line {} exceeded width {} (got {}): {:?}\n--- FULL SCREEN ---\n{}",
            idx + 1,
            max_width,
            w,
            line,
            screen
        );
    }
}

#[test]
fn snapshot_overview_and_accounts_real_quota_charts_120x40_and_80x24() {
    use delegate_tui::app::ViewTab;

    let mut app = make_rich_quota_and_charts_app();

    let forbidden = [
        "仅作提醒",
        "仅提醒",
        "仅提示",
        "不自动换号",
        "不做自动轮换",
        "真实额度",
        "真实额度优先",
        "agy /usage",
        "不调外部额度接口",
        "紧凑文字",
        "就地确认",
        "每1%≈",
        "每 1% ≈",
        "5h推算",
        "周推算",
        "近1h速",
        "[原始]",
    ];

    // 1. Overview ('1', default) 150x44
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);
    let ov_wide = render_to_string(&mut app, 150, 44);
    assert_lines_fit_width(&ov_wide, 150);
    assert!(ov_wide.contains("1 总览"), "{ov_wide}");
    assert!(ov_wide.contains("委派: 固定 alp… · 主控: alp…"), "{ov_wide}");
    assert!(ov_wide.contains("3 分钟前更新"), "{ov_wide}");
    assert!(ov_wide.contains("Gemini 5h"), "{ov_wide}");
    assert!(ov_wide.contains("Gemini 本周"), "{ov_wide}");
    assert!(ov_wide.contains("82%"), "{ov_wide}");
    assert!(ov_wide.contains("91%"), "{ov_wide}");
    assert!(ov_wide.contains("7d 用途"), "{ov_wide}");
    assert!(ov_wide.contains("7d 走势"), "{ov_wide}");
    assert!(!ov_wide.contains("Preview Tier: experimental pool active"), "unknown line should not show in overview: {ov_wide}");
    for bad in forbidden {
        assert!(!ov_wide.contains(bad), "forbidden copy {bad:?} in ov_wide:\n{ov_wide}");
    }

    // 2. Overview 80x24 (narrow single-column flow, zero misalignment)
    let ov_narrow = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov_narrow, 80);
    assert!(ov_narrow.contains("1总览"), "{ov_narrow}");
    assert!(ov_narrow.contains("alp…"), "{ov_narrow}");
    assert!(!ov_narrow.contains("alpha"), "account id should be masked by default:\n{ov_narrow}");
    assert!(!ov_narrow.contains("Preview Tier: experimental pool active"), "{ov_narrow}");
    for bad in forbidden {
        assert!(!ov_narrow.contains(bad), "forbidden copy {bad:?} in ov_narrow:\n{ov_narrow}");
    }

    // 3. Quota tab ('3') 150x44 (merged Accounts + Pools + 24h Sparkline + 7d Distribution & Efficiency)
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);
    let acct_wide = render_to_string(&mut app, 150, 44);
    assert_lines_fit_width(&acct_wide, 150);
    assert!(acct_wide.contains("3 额度"), "{acct_wide}");
    assert!(acct_wide.contains("alp… 额度池与 24h 走势 · 3 分钟前更新"), "{acct_wide}");
    assert!(!acct_wide.contains("alpha@example.test"), "email hidden by default: {acct_wide}");
    assert!(!acct_wide.contains("主力"), "label hidden by default: {acct_wide}");
    assert!(acct_wide.contains("5 小时") && acct_wide.contains("本周"), "{acct_wide}");
    assert!(acct_wide.contains("Preview Tier: experimental pool active"), "{acct_wide}");
    assert!(acct_wide.contains("Claude/GPT 5 小时额度在重置前用不"), "{acct_wide}");
    assert!(acct_wide.contains("Gemini 本周额度在重置前用不完"), "{acct_wide}");
    assert!(acct_wide.contains("手动记录: 本周剩余 95% · 5 小时剩余 90%"), "{acct_wide}");
    assert!(acct_wide.contains("近 24 小时每小时 Token 走势"), "{acct_wide}");
    assert!(acct_wide.contains("在跑 agy 进程 (1)"), "{acct_wide}");
    assert!(acct_wide.contains("近 7 天 Token 分布"), "{acct_wide}");
    assert!(acct_wide.contains("gemini-4-neon"), "{acct_wide}");
    assert!(acct_wide.contains("claude-sonnet-4"), "{acct_wide}");
    assert!(acct_wide.contains("近 7 天交付效率走势"), "{acct_wide}");
    assert!(acct_wide.contains("11-18") && acct_wide.contains("11-24"), "{acct_wide}");
    for bad in forbidden {
        if bad == "不自动换号" {
            continue;
        }
        assert!(!acct_wide.contains(bad), "forbidden copy {bad:?} in acct_wide:\n{acct_wide}");
    }

    // 4. Quota tab 80x30 (narrow stacked layout, zero misalignment)
    let acct_narrow = render_to_string(&mut app, 80, 30);
    assert_lines_fit_width(&acct_narrow, 80);
    assert!(acct_narrow.contains("账号与额度 · 委派:固定alp… · 主控:alp…"), "{acct_narrow}");
    assert!(acct_narrow.contains("alp… [主控] · 3 分钟前更新"), "{acct_narrow}");
    assert!(!acct_narrow.contains("alpha@example.test"), "email hidden by default: {acct_narrow}");
    assert!(acct_narrow.contains("5 小时"), "{acct_narrow}");
    for bad in forbidden {
        if bad == "不自动换号" {
            continue;
        }
        assert!(!acct_narrow.contains(bad), "forbidden copy {bad:?} in acct_narrow:\n{acct_narrow}");
    }

    if std::env::var("PRINT_TUI_SNAPSHOTS").as_deref() == Ok("1") {
        println!("\n=== OVERVIEW 150x44 ===\n{ov_wide}");
        println!("\n=== OVERVIEW 80x24 ===\n{ov_narrow}");
        println!("\n=== QUOTA 150x44 ===\n{acct_wide}");
        println!("\n=== QUOTA 80x30 ===\n{acct_narrow}");
    }
}

#[test]
fn quota_estimate_reports_depletion_when_earlier_than_reset() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::model::QuotaEtaStatus;

    let mut app = make_rich_quota_and_charts_app();
    // Make fiveHour run out in 90 minutes (before 2h30m reset) and weekly in 3 days (before 6d9h reset).
    if let Some(alpha) = app.snapshot.agy_accounts.accounts.first_mut() {
        if let Some(est) = alpha.quota_estimate.as_mut() {
            if let Some(fh) = est.five_hour.as_mut() {
                fh.status = QuotaEtaStatus::Depletes;
                fh.alert = true;
                fh.fast_minutes = Some(85);
                fh.mid_minutes = Some(90);
                fh.slow_minutes = Some(100);
            }
            if let Some(wk) = est.weekly.as_mut() {
                wk.status = QuotaEtaStatus::Depletes;
                wk.alert = true;
                wk.fast_minutes = Some(3 * 24 * 60);
                wk.mid_minutes = Some(3 * 24 * 60);
                wk.slow_minutes = Some(3 * 24 * 60);
            }
        }
    }

    // Overview ('1', default) keeps the quota card depletion note + `3 额度(!)` tab badge, but does NOT show the top alert strip.
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);
    let ov = render_to_string(&mut app, 150, 40);
    assert_lines_fit_width(&ov, 150);
    assert!(
        !ov.contains("▲ 告警"),
        "depletion before reset must not trigger top alert strip:\n{ov}"
    );
    assert!(ov.contains("3 额度(!)"), "tab badge should stay:\n{ov}");
    assert!(ov.contains("⚠ 约 3d") && ov.contains("⚠ 约 1h3"), "{ov}");

    // Quota tab ('3') shows both windows clearly without truncation, and no top alert strip.
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let acct = render_to_string(&mut app, 150, 44);
    assert_lines_fit_width(&acct, 150);
    assert!(
        !acct.contains("▲ 告警"),
        "quota tab must not show top alert strip for depletion:\n{acct}"
    );
    assert!(acct.contains("按近 30 分钟额度变化（在跑 1），Claude/GPT 5 小时额度约 1 小时 30"), "{acct}");
    assert!(acct.contains("分钟后用完"), "{acct}");
    assert!(
        acct.contains("按近 24 小时额度变化（在跑 1），Gemini 本周额度约 3 天后用完"),
        "{acct}"
    );
}

#[test]
fn work_view_renders_stale_badges_colors_missing_brief_and_top_bar_count() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_snapshot_json;
    use ratatui::style::Color;

    // generatedAt = 2026-11-24T12:00:00Z
    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-24T12:00:00Z",
        "seq": 10,
        "repos": [],
        "work": [
            {
                "id": "Q01",
                "title": "所有者项不老化不标缺说明",
                "repo": "/repo/demo",
                "state": "attention",
                "owner": {"kind": "nod", "ask": "所有者项不老化"},
                "stateSince": "2026-11-22T00:00:00Z"
            },
            {
                "id": "W001",
                "title": "一倍老化待闭环",
                "repo": "/repo/demo",
                "state": "verify",
                "doneWhen": "验证",
                "stateSince": "2026-11-24T07:00:00Z",
                "focus": "待闭环"
            },
            {
                "id": "W002",
                "title": "两倍老化待闭环",
                "repo": "/repo/demo",
                "state": "verify",
                "doneWhen": "验证",
                "stateSince": "2026-11-24T03:00:00Z",
                "focus": "待闭环"
            },
            {
                "id": "W003",
                "title": "一倍老化就绪",
                "repo": "/repo/demo",
                "state": "ready",
                "brief": "docs/w3.md",
                "stateSince": "2026-11-24T02:00:00Z",
                "focus": "可派发 10h"
            },
            {
                "id": "W004",
                "title": "两倍老化缺说明就绪",
                "repo": "/repo/demo",
                "state": "ready",
                "stateSince": "2026-11-23T18:00:00Z",
                "focus": "可派发"
            },
            {
                "id": "W005",
                "title": "新鲜缺说明就绪",
                "repo": "/repo/demo",
                "state": "ready",
                "stateSince": "2026-11-24T11:30:00Z",
                "focus": "可派发"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw, None, None).unwrap();
    let counts = snap.work_counts();
    assert_eq!(counts.stale, 4, "W001/W002/W003/W004 should be stale, not Q01 or W005");

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/repo/demo"),
        2,
    );
    app.tab = ViewTab::Work;
    assert_eq!(app.tab, ViewTab::Work);

    // Move selection away from W001..W005 (keep on Q01 at top) so fg colors are not reversed.
    // Use 160 cols (54:46 dual pane) so left pane shows `老化 4` + all stale badges cleanly.
    let backend = TestBackend::new(160, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    let buf = terminal.backend().buffer().clone();

    let mut rows_text = Vec::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        let mut x = 0u16;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            line.push_str(sym);
            let w = display_width(sym).max(1) as u16;
            x = x.saturating_add(w);
        }
        rows_text.push(line);
    }
    let screen = rows_text.join("\n");

    // Work pane title shows 老化 4
    assert!(screen.contains("老化 4"), "work pane missing 老化 4:\n{screen}");

    // Check row tail markers and colors (scan left pane area only so we hit the tail badge, not the right detail card)
    let left_limit = (buf.area.width as usize * 54) / 100;
    let find_cell_fg = |row_needle: &str, token_first_char: &str| -> Option<Color> {
        for y in 0..buf.area.height {
            if !rows_text[y as usize].contains(row_needle) {
                continue;
            }
            for x in (0..left_limit.min(buf.area.width as usize)).rev() {
                if buf[(x as u16, y)].symbol() == token_first_char {
                    return Some(buf[(x as u16, y)].fg);
                }
            }
        }
        None
    };

    assert!(screen.contains("W001") && screen.contains("停 5h"), "{screen}");
    assert!(screen.contains("W002") && screen.contains("停 9h"), "{screen}");
    assert!(screen.contains("W003") && screen.contains("停 10h"), "{screen}");
    let w003_line = rows_text.iter().find(|l| l.contains("W003")).unwrap();
    assert_eq!(w003_line.matches("10h").count(), 1, "duration must not appear twice: {w003_line}");
    assert!(screen.contains("W004") && screen.contains("停 18h") && screen.contains("缺说明"), "{screen}");
    assert!(screen.contains("W005") && screen.contains("缺说明"), "{screen}");
    // Q01 row must not have 停 or 缺说明
    let q01_line = rows_text.iter().find(|l| l.contains("Q01")).unwrap();
    assert!(!q01_line.contains("停 ") && !q01_line.contains("缺说明"), "{q01_line}");

    // 1x threshold -> Yellow (STATUS_PENDING), 2x threshold -> Red (STATUS_FAILED)
    assert_eq!(find_cell_fg("W001", "停"), Some(Color::Yellow));
    assert_eq!(find_cell_fg("W002", "停"), Some(Color::Red));
    assert_eq!(find_cell_fg("W003", "停"), Some(Color::Yellow));
    assert_eq!(find_cell_fg("W004", "停"), Some(Color::Red));
    assert_eq!(find_cell_fg("W005", "缺"), Some(Color::Yellow));

    // Compact layout (<70 cols) also shows 老化 4, 停 Nh, 缺说明 without overflow
    let compact = render_to_string(&mut app, 60, 30);
    assert_lines_fit_width(&compact, 60);
    assert!(compact.contains("老化 4"), "{compact}");
    assert!(compact.contains("停 5h"), "{compact}");
    assert!(compact.contains("停 9h"), "{compact}");
    assert!(compact.contains("缺说明"), "{compact}");

    // When no stale items exist, Work pane does NOT show 老化
    let fresh_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-24T12:00:00Z",
        "seq": 11,
        "repos": [],
        "work": [
            {
                "id": "W010",
                "title": "新鲜带说明",
                "repo": "/repo/demo",
                "state": "ready",
                "brief": "docs/w10.md",
                "stateSince": "2026-11-24T11:00:00Z",
                "focus": "可派发"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let fresh_snap = parse_snapshot_json(fresh_raw, None, None).unwrap();
    let mut fresh_app = App::new(
        fresh_snap,
        PathBuf::from("delegate"),
        PathBuf::from("/repo/demo"),
        2,
    );
    let fresh_screen = render_to_string(&mut fresh_app, 120, 20);
    assert!(!fresh_screen.contains("老化"), "{fresh_screen}");
    assert!(!fresh_screen.contains("缺说明"), "{fresh_screen}");
}

#[test]
fn accounts_default_masked_and_toggle_full_with_i_while_y_copies_full_id() {
    use delegate_tui::app::{AppAction, ViewTab};
    use delegate_tui::data::parse_agy_accounts_json;

    let raw_accounts = r#"{
        "root": "/tmp/fake-home/.config/delegate/agy-accounts",
        "active": "nova-primary",
        "liveEmail": "nova@example.test",
        "liveDrifted": false,
        "runningAgy": [
            {"pid": 33057, "run": "20261124-155318-call-orphan", "cmdline": "/home/user/.local/libexec/agy --input-format stream-json --output-format stream-json"},
            {"pid": 2896311, "cmdline": "/bin/sh /home/user/.local/bin/agy --agent aia-lead"}
        ],
        "accounts": [
            {
                "id": "nova-primary",
                "email": "nova@example.test",
                "label": "Orbit Tester",
                "active": true,
                "lastUsedAt": "2026-11-24T00:08:00Z",
                "fileCount": 6,
                "usage": {
                    "oneHour": {"total": 56500000},
                    "fiveHour": {"total": 496400000},
                    "sevenDay": {"total": 557000000},
                    "hourly24h": [0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,10000000,20000000,30000000,40000000,50000000,60000000,50000000,56500000]
                },
                "quota": {
                    "fetchedAt": "2026-11-24T08:00:00Z",
                    "ageSeconds": 60,
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini", "window": "weekly", "windowLabel": "Weekly Limit Remaining", "remainingPct": 87.0, "resetInSeconds": 558000},
                        {"pool": "Claude/GPT", "window": "fiveHour", "windowLabel": "5-Hour Limit Remaining", "remainingPct": 100.0, "resetInSeconds": 15300}
                    ]
                }
            },
            {
                "id": "orbit-backup",
                "email": "orbit@example.test",
                "label": "",
                "active": false,
                "lastUsedAt": "",
                "fileCount": 4,
                "usage": {"hourly24h": [0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}
            }
        ]
    }"#;

    let agy_accounts = parse_agy_accounts_json(raw_accounts);
    let snap = AppSnapshot {
        agy_accounts,
        refreshed_at: "16:17:40".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);

    // Overview ('1', default): accounts masked (`nov…`, compact backup `orb`), no full id / label leaked
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);
    let ov = render_to_string(&mut app, 140, 40);
    assert!(ov.contains("nov…"), "{ov}");
    assert!(ov.contains("其余: orb"), "{ov}");
    assert!(!ov.contains("备用"), "overview must not use legacy 备用 label:\n{ov}");
    assert!(!ov.contains("nova-primary"), "full account name leaked on overview:\n{ov}");
    assert!(!ov.contains("orbit-backup"), "full account name leaked on overview:\n{ov}");
    assert!(!ov.contains("Orbit Tester"), "label leaked on overview:\n{ov}");

    // Quota tab ('3'): default masked, no email column, no label, one-line procs without cmdline
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);
    let masked = render_to_string(&mut app, 140, 40);
    assert!(masked.contains("nov…"), "{masked}");
    assert!(masked.contains("orb…"), "{masked}");
    assert!(!masked.contains("nova-primary"), "full id leaked:\n{masked}");
    assert!(!masked.contains("example.test"), "email leaked:\n{masked}");
    assert!(!masked.contains("Orbit Tester"), "label leaked:\n{masked}");
    assert!(!masked.contains("邮箱"), "email column header should be removed:\n{masked}");
    assert!(masked.contains("i 显隐全称") || masked.contains("i 全称"), "footer should show `i`:\n{masked}");
    assert!(masked.contains("33057 · call-orphan"), "{masked}");
    assert!(masked.contains("2896311 · aia-lead"), "{masked}");
    assert!(!masked.contains("--input-format"), "cmdline should not be printed:\n{masked}");

    // `y` still copies the full account id even while masked
    let y_act = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(
        y_act,
        AppAction::CopyClipboard("delegate agy account use nova-primary".to_string())
    );

    // Press `i` -> selected account reveals full id, email, and label; other account stays masked
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
    let revealed = render_to_string(&mut app, 140, 40);
    assert!(revealed.contains("nova-primary"), "{revealed}");
    assert!(revealed.contains("nova@example.test"), "{revealed}");
    assert!(revealed.contains("Orbit Tester"), "{revealed}");
    assert!(revealed.contains("orb…"), "{revealed}");
    assert!(!revealed.contains("orbit-backup"), "unselected account must stay masked:\n{revealed}");

    // Press `i` again -> restores masked default
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
    let remasked = render_to_string(&mut app, 140, 40);
    assert!(!remasked.contains("nova-primary"), "second `i` should hide full id:\n{remasked}");
    assert!(!remasked.contains("example.test"), "second `i` should hide email:\n{remasked}");
    assert!(!remasked.contains("Orbit Tester"), "second `i` should hide label:\n{remasked}");
}

#[test]
fn quota_row_has_space_between_bar_and_text_and_never_overflows_at_80_and_120_cols() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_agy_accounts_json;

    let raw_accounts = r#"{
        "root": "/tmp/fake-home/.config/delegate/agy-accounts",
        "active": "nova-primary",
        "liveEmail": "nova@example.test",
        "liveDrifted": false,
        "runningAgy": [],
        "accounts": [
            {
                "id": "nova-primary",
                "email": "nova@example.test",
                "active": true,
                "fileCount": 6,
                "quota": {
                    "fetchedAt": "2026-11-24T08:00:00Z",
                    "ageSeconds": 60,
                    "ok": true,
                    "entries": [
                        {"pool": "Gemini", "window": "weekly", "windowLabel": "Weekly Limit Remaining", "remainingPct": 87.0, "resetInSeconds": 558000},
                        {"pool": "Gemini", "window": "fiveHour", "windowLabel": "5-Hour Limit Remaining", "remainingPct": 87.0, "resetInSeconds": 10260},
                        {"pool": "Claude/GPT", "window": "weekly", "windowLabel": "Weekly Limit Remaining", "remainingPct": 90.0, "resetInSeconds": 237600},
                        {"pool": "Claude/GPT", "window": "fiveHour", "windowLabel": "5-Hour Limit Remaining", "remainingPct": 100.0, "resetInSeconds": 15300}
                    ]
                }
            }
        ]
    }"#;

    let agy_accounts = parse_agy_accounts_json(raw_accounts);
    let snap = AppSnapshot {
        agy_accounts,
        refreshed_at: "16:17:40".into(),
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);

    // 140x40 Overview ('1') & Quota ('3'): bar has 1 space before `剩余`/pct, and nothing trails after `重置`
    for tab_key in ['1', '3'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(tab_key), KeyModifiers::NONE));
        let screen = render_to_string(&mut app, 140, 40);
        assert_lines_fit_width(&screen, 140);
        assert!(
            !screen.contains("█剩余") && !screen.contains("░剩余"),
            "bar must be separated from text by a space:\n{screen}"
        );
        for line in screen.lines() {
            if let Some(pos) = line.find("后重置") {
                let after = &line[pos + "后重置".len()..];
                let before_border = after.split('│').next().unwrap_or(after);
                assert!(
                    !before_border.chars().any(|c| ('▏'..='█').contains(&c) || c == '░'),
                    "bar overflowed after text on line: {line}"
                );
            }
        }
    }

    // 80x24 Overview & Quota: fits cleanly within 80 cols with no overflow
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);
    let ov80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov80, 80);

    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);
    let acct80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&acct80, 80);
    assert!(!acct80.contains("█剩余"), "{acct80}");
}

#[test]
fn runs_time_uses_finished_at_and_model_shows_alias_dot_thinking() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-24T08:17:00Z",
        "repos": [{
            "path": "/repo/demo",
            "runs": [
                {
                    "run": "20261124-114742-work-hygiene",
                    "name": "work-hygiene",
                    "state": "answered",
                    "mode": "read-only",
                    "modelName": "neon-med",
                    "ageSeconds": 144,
                    "elapsedSeconds": 142,
                    "finishedAt": "2026-11-24T03:50:06Z"
                },
                {
                    "run": "20261124-150000-hydro-check",
                    "name": "hydro-check",
                    "state": "answered",
                    "mode": "read-only",
                    "modelName": "hydrogen",
                    "thinking": "high",
                    "ageSeconds": 60,
                    "elapsedSeconds": 58,
                    "finishedAt": "2026-11-24T06:17:00Z"
                }
            ],
            "cleanedNotes": []
        }],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw, None, None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/repo/demo"), 5);
    assert!(app.jump_to_run_by_id("20261124-114742-work-hygiene"));
    let screen1 = render_to_string(&mut app, 140, 30);

    // finishedAt is 4h27m ago — detail pane must NOT show `刚刚` from stale ageSeconds
    assert!(!screen1.contains("刚刚"), "stale ageSeconds caused 刚刚:\n{screen1}");
    assert!(screen1.contains("4 小时前完成"), "{screen1}");
    assert!(screen1.contains("neon·中"), "{screen1}");

    assert!(app.jump_to_run_by_id("20261124-150000-hydro-check"));
    let screen2 = render_to_string(&mut app, 140, 30);
    assert!(screen2.contains("2 小时前完成"), "{screen2}");
    assert!(screen2.contains("hydrogen·高"), "{screen2}");
}

#[test]
fn work_owner_missing_advice_tag_and_waiting_work_section_on_q_card() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-24T12:00:00Z",
        "seq": 12,
        "repos": [],
        "work": [
            {
                "id": "Q01",
                "title": "旧空壳点头项",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "attention",
                "owner": {"kind": "nod", "ask": "旧空壳点头项"},
                "stateSince": "2026-11-24T10:00:00Z",
                "focus": "等你点头"
            },
            {
                "id": "Q02",
                "title": "路由切换方案",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "attention",
                "owner": {
                    "kind": "nod",
                    "ask": "是否切到方案 A？",
                    "recommendation": "建议选 A",
                    "ifUndecided": "维持旧路由",
                    "cost": "半天"
                },
                "stateSince": "2026-11-24T10:00:00Z",
                "focus": "等你点头"
            },
            {
                "id": "D001",
                "title": "方向调研",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "active",
                "owner": {"kind": "direction", "ask": "方向调研"},
                "stateSince": "2026-11-24T10:00:00Z",
                "focus": "方向"
            },
            {
                "id": "W001",
                "title": "落地新路由",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "blocked",
                "doneWhen": "灰度与单测全绿",
                "brief": "docs/plan/routing.md",
                "waitOn": ["owner:Q02"],
                "stateSince": "2026-11-24T10:05:00Z",
                "focus": "等所有者 Q02"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw, None, None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/repo/demo"), 2);

    app.tab = delegate_tui::app::ViewTab::Work;
    let list_screen = render_to_string(&mut app, 150, 24);
    let q01_line = list_screen
        .lines()
        .find(|l| l.contains("Q01") && !l.starts_with('╭'))
        .expect("Q01 row");
    let q02_line = list_screen
        .lines()
        .find(|l| l.contains("Q02") && !l.starts_with('╭'))
        .expect("Q02 row");
    let d001_line = list_screen
        .lines()
        .find(|l| l.contains("D001") && !l.starts_with('╭'))
        .expect("D001 row");
    assert!(q01_line.contains("缺建议"), "incomplete Q01 must show 缺建议: {q01_line}");
    assert!(!q02_line.contains("缺建议"), "complete Q02 must not show 缺建议: {q02_line}");
    assert!(!d001_line.contains("缺建议"), "direction D001 must not show 缺建议: {d001_line}");

    // Move selection to Q02 -> right pane immediately shows 在等它的工作 with W001 details
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let card_screen = render_to_string(&mut app, 170, 32);
    assert!(card_screen.contains("在等它的工作"), "{card_screen}");
    assert!(card_screen.contains("[W001] 落地新路由"), "{card_screen}");
    assert!(card_screen.contains("完成条件：灰度与单测全绿"), "{card_screen}");
    assert!(
        card_screen.contains("说明：docs/plan/") && card_screen.contains("routing.md"),
        "{card_screen}"
    );
}

#[test]
fn tui_eta_overview_runs_work_and_compact_phone_6col_badges() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-25T03:00:00Z",
        "seq": 50,
        "repos": [
            {
                "path": "/repo/demo",
                "runsDir": "/repo/demo/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261125-025000-live-a",
                        "name": "live-a",
                        "state": "running",
                        "agent": "pi",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 600,
                        "ageSeconds": 600,
                        "eta": {
                            "stage": "agent_work",
                            "stageLabel": "模型工作中",
                            "stoppedClock": false,
                            "shortText": "预计 03:40 交付（p75 04:10）",
                            "compactBadge": "~03:40",
                            "detailText": "预估：03:40 交付（p75 04:10）〔模型工作中 10m，剩 ~40m〕",
                            "toDelivered": {"p50Clock": "03:40", "p75Clock": "04:10", "anomaly": false},
                            "isPrior": false
                        }
                    },
                    {
                        "run": "20261125-023000-blocked-b",
                        "name": "blocked-b",
                        "state": "delivered",
                        "agent": "pi",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 300,
                        "ageSeconds": 1800,
                        "question": true,
                        "eta": {
                            "stage": "blocked",
                            "stageLabel": "停表阻塞",
                            "stoppedClock": true,
                            "shortText": "卡在主控·提问 12m",
                            "compactBadge": "卡主控",
                            "detailText": "停表：卡在主控·提问 12m",
                            "blocker": {"kind": "controller_question", "who": "主控", "label": "卡在主控·提问 12m", "compact": "卡主控"},
                            "isPrior": false
                        }
                    }
                ],
                "cleanedNotes": []
            }
        ],
        "work": [
            {
                "id": "W012",
                "title": "实现缓存层",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "active",
                "runs": ["20261125-025000-live-a"],
                "focus": "在跑",
                "eta": {
                    "stoppedClock": false,
                    "shortText": "预计 04:30 合入（p75 05:00）",
                    "focusBadge": "~04:30",
                    "compactBadge": "~04:30",
                    "remaining": {"p50Clock": "04:30", "p75Clock": "05:00"},
                    "isPrior": false
                }
            },
            {
                "id": "W013",
                "title": "接入下游监控",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "blocked",
                "waitOn": ["work_applied:W012"],
                "focus": "等 W012",
                "eta": {
                    "stoppedClock": false,
                    "shortText": "等 W012·预计 05:10 合入（p75 06:00）",
                    "focusBadge": "等W012(~05:10)",
                    "compactBadge": "~05:10",
                    "remaining": {"p50Clock": "05:10", "p75Clock": "06:00"},
                    "isPrior": false
                }
            },
            {
                "id": "W014",
                "title": "等待所有者拍板",
                "repo": "/repo/demo",
                "repoLabel": "demo",
                "state": "blocked",
                "waitOn": ["owner:Q03"],
                "focus": "等所有者 Q03",
                "eta": {
                    "stoppedClock": true,
                    "shortText": "卡在所有者 [Q03]·解锁后约 1.2–1.7h",
                    "focusBadge": "卡所有者Q03",
                    "compactBadge": "卡所有",
                    "blocker": {"kind": "owner", "who": "所有者", "label": "卡在所有者 [Q03]", "compact": "卡所有"},
                    "isPrior": false
                }
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "eta": {
            "wave": {
                "activeCount": 1,
                "runningCount": 1,
                "queuedCount": 0,
                "blockedCount": 1,
                "earliestP50Clock": "03:40",
                "waveP50Clock": "03:40",
                "waveP75Clock": "04:10",
                "isPrior": false,
                "blockers": [
                    {"run": "20261125-023000-blocked-b", "name": "blocked-b", "kind": "controller_question", "compact": "卡主控", "label": "卡在主控·提问 12m"}
                ]
            },
            "work": {
                "writeChains": 2,
                "depth": 2,
                "activeCount": 1,
                "devWallRange": "1.5–2.2h",
                "earliestFinishP50Clock": "05:10",
                "earliestFinishP75Clock": "06:00",
                "externalWaitCount": 0,
                "ownerBlocked": [{"id": "W014"}],
                "blockers": [],
                "headline": "推进 1.5–2.2h（2写链/深2，p50 05:10 / p75 06:00） + 卡所有者 1",
                "isPrior": false
            },
            "queue": {"writeChains": 0, "depth": 0, "activeCount": 0, "devWallRange": "<5m", "ownerBlocked": [], "blockers": [], "headline": ""}
        }
    }"#;

    let snap = parse_snapshot_json(raw, None, None).expect("snapshot with eta parses");
    assert_eq!(snap.eta.wave.active_count, 1);
    assert_eq!(snap.eta.wave.blocked_count, 1);
    assert_eq!(snap.eta.work.write_chains, 2);

    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/repo/demo"), 2);

    // 1. Overview ('1', default) wide (140x40): running & wave ETA card with wave clock + blocked item in attention card
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_wide = render_to_string(&mut app, 140, 40);
    assert_lines_fit_width(&ov_wide, 140);
    assert!(ov_wide.contains("正在运行与波次预估"), "{ov_wide}");
    assert!(ov_wide.contains("本波 03:40"), "{ov_wide}");
    assert!(ov_wide.contains("blocked-b"), "{ov_wide}");

    // 2. Overview narrow (80x24): shows running wave ETA & attention without overflow
    let ov_narrow = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov_narrow, 80);
    assert!(ov_narrow.contains("正在运行"), "{ov_narrow}");
    assert!(ov_narrow.contains("live-a"), "{ov_narrow}");

    // 3. Work ('2') wide (180x32): shows wide focusBadge, pane title finish clock, and RunSub detail ETA line
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let work_wide = render_to_string(&mut app, 180, 32);
    assert_lines_fit_width(&work_wide, 180);
    assert!(work_wide.contains("05:10"), "{work_wide}");
    assert!(work_wide.contains("~04:30"), "{work_wide}");
    assert!(work_wide.contains("等 W012 合入 (~05:10)") || work_wide.contains("~05:10"), "{work_wide}");
    assert!(!work_wide.contains("等 W012 合入 等W012"), "duplicate wait badge:\n{work_wide}");
    assert!(work_wide.contains("卡所有者Q03"), "{work_wide}");

    // Jumping to blocked-b run sub-row shows stopped-clock ETA detail in right pane
    assert!(app.jump_to_run_by_id("20261125-023000-blocked-b"));
    let run_detail = render_to_string(&mut app, 140, 32);
    assert_lines_fit_width(&run_detail, 140);
    assert!(run_detail.contains("停表：卡在主控·提问 12m"), "{run_detail}");

    // 4. Work compact/phone (60x24 < 70 cols): strictly <= 6 col badges only!
    let work_phone = render_to_string(&mut app, 60, 24);
    assert_lines_fit_width(&work_phone, 60);
    assert!(work_phone.contains("~04:30"), "{work_phone}");
    assert!(work_phone.contains("~05:10"), "{work_phone}");
    assert!(work_phone.contains("卡所有"), "{work_phone}");
    assert!(!work_phone.contains("卡所有者Q03"), "compact phone view must use 6-col badge:\n{work_phone}");
    assert!(!work_phone.contains("等W012(~05:10)"), "compact phone view must use 6-col badge:\n{work_phone}");
}

#[test]
fn tui_polish_1125_fixes_collected_time_narrow_names_tier_dedup_local_time_lane_fold_and_procs() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_snapshot_json;
    use delegate_tui::model::shorten_running_cmd;

    // 1. Unit assertions for running-command shortening (Item 3) & UTF-8 safety
    assert_eq!(
        shorten_running_cmd("/home/user/.local/bin/delegate lane cargo xtask infra-test"),
        "cargo xtask infra-test"
    );
    assert_eq!(
        shorten_running_cmd("bash -lc 'TMPDIR=/tmp /home/user/.local/bin/uv run pytest -q'"),
        "uv run pytest"
    );
    assert_eq!(shorten_running_cmd("SCRATCH=/home/user/.gemini/foo"), "");
    assert_eq!(
        delegate_tui::model::parse_iso_utc_epoch("2026-11-25T05:18:中文"),
        None
    );

    // 2. Full snapshot covering Items 1, 3, 4, 5, 6, 7, 8, 9, 10c
    let snap_json = r#"{
        "generatedAt": "2026-11-25T04:15:00Z",
        "repos": [
            {
                "path": "/home/user/norvane",
                "runs": [
                    {
                        "run": "20261125-015401-org-step3-switcher",
                        "name": "org-step3-switcher",
                        "state": "delivered",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 25200,
                        "finishedAgoSeconds": 25200,
                        "changes": {"files": 38, "added": 1200, "deleted": 100},
                        "accept": {"ok": true},
                        "eta": {"compactBadge": "卡主控", "stoppedClock": true}
                    },
                    {
                        "run": "20261124-222515-org-step3-storage",
                        "name": "org-step3-storage",
                        "state": "delivered",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 39600,
                        "finishedAgoSeconds": 39600,
                        "changes": {"files": 32, "added": 900, "deleted": 80},
                        "accept": {"ok": true}
                    },
                    {
                        "run": "20261125-114020-gate-fix-1125",
                        "name": "gate-fix-1125",
                        "state": "running",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 1800,
                        "activity": {
                            "kind": "running_command",
                            "label": "跑命令",
                            "cmd": "/home/user/.local/bin/delegate lane cargo xtask infra-test"
                        },
                        "eta": {"compactBadge": "~12:45", "stoppedClock": false}
                    },
                    {
                        "run": "20261125-115613-phys2-t02-throughput",
                        "name": "phys2-t02-throughput",
                        "state": "delivered",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 1200,
                        "finishedAgoSeconds": 900
                    },
                    {
                        "run": "20261125-115816-7ddc",
                        "name": "reply to phys2-t02-throughput",
                        "parent": "20261125-115613-phys2-t02-throughput",
                        "state": "delivered",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 600,
                        "finishedAgoSeconds": 300
                    },
                    {
                        "run": "20261125-120500-9abc",
                        "name": "reply to phys2-t02-throughput",
                        "parent": "20261125-115816-7ddc",
                        "state": "running",
                        "mode": "write",
                        "tier": "write",
                        "modelName": "neon",
                        "ageSeconds": 120
                    }
                ],
                "cleanedNotes": [
                    {"run": "20261120-010000-old-note", "name": "old-note", "state": "cleaned", "cleaned": true}
                ]
            }
        ],
        "events": [
            {"seq": 100, "at": "2026-11-25T04:05:00Z", "kind": "lane_acquired", "repo": "norvane", "run": "20261125-115816-7ddc", "payload": {"label": "cargo test"}},
            {"seq": 101, "at": "2026-11-25T04:06:00Z", "kind": "lane_released", "repo": "norvane", "run": "20261125-115816-7ddc", "payload": {"label": "cargo test"}},
            {"seq": 102, "at": "2026-11-25T04:14:00Z", "kind": "delivered", "repo": "norvane", "run": "20261125-115816-7ddc", "payload": {"state": "delivered"}}
        ],
        "work": [
            {
                "id": "W043",
                "repo": "/home/user/norvane",
                "title": "小智搬去 alpha",
                "state": "blocked",
                "focus": "暂缓至 2026-11-25T05:18",
                "waitOn": ["after_time:2026-11-25T05:18:00Z"],
                "eta": {"focusBadge": "等13:18", "compactBadge": "等13:18", "stoppedClock": true}
            },
            {
                "id": "W110",
                "repo": "/home/user/norvane",
                "title": "物理阶段 2",
                "state": "blocked",
                "waitOn": ["run_delivered:20261125-115816-7ddc"],
                "waitOnStatus": [
                    {"cond": "run_delivered:20261125-115816-7ddc", "satisfied": false, "detail": "等 20261125-115816-7ddc 交付"}
                ]
            }
        ],
        "agyAccounts": {
            "active": "nova-primary",
            "runningAgy": [
                {"pid": 2119879, "run": "20261125-015401-org-step3-switcher", "runName": "org-step3-switcher", "role": "reviewer", "round": "round-1", "cmdline": "agy"},
                {"pid": 539385, "run": "20261125-114020-gate-fix-1125", "runName": "gate-fix-1125", "role": "author", "cmdline": "agy"}
            ],
            "accounts": [
                {
                    "id": "nova-primary",
                    "email": "nova@example.test",
                    "active": true,
                    "lastUsedAt": "2026-11-25T04:10:00Z",
                    "fileCount": 6,
                    "quota": {
                        "fetchedAt": "2026-11-25T04:14:00Z",
                        "ageSeconds": 60,
                        "ok": true,
                        "entries": [
                            {"pool": "Claude/GPT", "window": "fiveHour", "windowLabel": "5-Hour Limit Remaining", "remainingPct": 100.0, "resetInSeconds": 17820}
                        ]
                    }
                }
            ]
        }
    }"#;

    let snap = parse_snapshot_json(snap_json, Some(Path::new("/home/user")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/user/norvane"), 5);

    // Tab 1 (Work, default) wide (180x45):
    // - Item 3: shortened running cmd [cargo xtask infra-test] without /home/user/.local/bin
    // - Item 5: detail pane shows `neon · write` once (no `write · write`)
    // - Item 6 & 7: single local time, TimedWait isolated, run name instead of run id
    assert!(app.jump_to_run_by_id("20261125-114020-gate-fix-1125"));
    let work_wide = render_to_string(&mut app, 180, 45);
    assert!(!work_wide.contains("213503982334601"), "bogus u64::MAX days leaked:\n{work_wide}");
    assert!(work_wide.contains("[cargo"), "short cmd missing:\n{work_wide}");
    assert!(!work_wide.contains("/home/user"), "raw HOME path leaked:\n{work_wide}");
    assert!(work_wide.contains("neon · write"), "{work_wide}");
    assert!(!work_wide.contains("write · write"), "duplicate tier/mode:\n{work_wide}");
    assert!(!work_wide.contains("2026-11-25T05:18"), "UTC ISO leaked in work row:\n{work_wide}");
    assert!(!work_wide.contains("等13:18"), "duplicate ETA badge leaked in work row:\n{work_wide}");
    assert!(work_wide.contains("定时等待"), "pure after_time item should be in TimedWait bucket:\n{work_wide}");
    assert!(work_wide.contains("等 phys2-t02-throughput 交付") || work_wide.contains("等 phys2-t02-thro"), "run name missing:\n{work_wide}");
    let w110_row = work_wide
        .lines()
        .find(|l| l.contains("W110") && !l.starts_with('╭'))
        .expect("W110 row");
    assert!(!w110_row.contains("20261125-115816-7ddc"), "non-leaf reply run id leaked in work row:\n{w110_row}");

    // Tab 1 narrow (100x30): keeps both org-step3-switcher and org-step3-storage distinguishable
    let runs_narrow = render_to_string(&mut app, 100, 30);
    assert!(runs_narrow.contains("org-step3-switcher"), "narrow truncated switcher:\n{runs_narrow}");
    assert!(runs_narrow.contains("org-step3-storage"), "narrow truncated storage:\n{runs_narrow}");

    // Tab 3 (Quota) narrow (100x30): Item 10c ensures space between `5 小时` and `剩余`
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let q_narrow = render_to_string(&mut app, 100, 30);
    assert!(!q_narrow.contains("5 小时剩余"), "quota label glued to 剩余:\n{q_narrow}");
    assert!(q_narrow.contains("5 小时") && q_narrow.contains("剩余 100%"), "{q_narrow}");

    // Tab 4 (Events): Item 8 hides lane_acquired/released by default, shows chain name, local time
    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Events);
    let ev_screen = render_to_string(&mut app, 140, 30);
    assert!(ev_screen.contains("事件时间线 (显示 1 条 · 已隐2槽位"), "{ev_screen}");
    assert!(!ev_screen.contains("占槽"), "lane events should be hidden by default:\n{ev_screen}");
    assert!(ev_screen.contains("phys2-t02-throughput"), "non-leaf reply run should resolve to chain name:\n{ev_screen}");
    assert!(!ev_screen.contains("[norvane] 20261125-115816-7ddc"), "non-leaf reply run id leaked in event list:\n{ev_screen}");
    assert!(!ev_screen.contains("2026-11-25T04:14:00Z"), "detail should use local time:\n{ev_screen}");
    // Toggle 'l' shows lane events
    app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    let ev_with_lane = render_to_string(&mut app, 140, 30);
    assert!(ev_with_lane.contains("事件时间线 (显示 3 条 · 含槽位"), "{ev_with_lane}");
    assert!(ev_with_lane.contains("占槽"), "{ev_with_lane}");

    // Tab 3 (Quota): Item 9 shows repo + run name + role (`审稿 round-1`, `作者`)
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let acct_screen = render_to_string(&mut app, 150, 35);
    assert!(
        acct_screen.contains("2119879 · [norvane] org-step3-switcher（审稿 round-1）"),
        "{acct_screen}"
    );
    assert!(
        acct_screen.contains("539385 · [norvane] gate-fix-1125（作者）"),
        "{acct_screen}"
    );
}

#[test]
fn quota_identity_mismatch_marks_unupdated_in_overview_and_accounts() {
    let mut app = make_rich_quota_and_charts_app();
    if let Some(alpha) = app.snapshot.agy_accounts.accounts.first_mut() {
        if let Some(q) = alpha.quota.as_mut() {
            q.ok = false;
            q.identity_mismatch = true;
            q.error = Some("身份不符，未更新".to_string());
        }
    }

    // Overview ('1', default) wide (140x40) & narrow (80x24)
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_wide = render_to_string(&mut app, 140, 40);
    assert!(ov_wide.contains("身份不符，未更新"), "overview wide missing mismatch badge:\n{ov_wide}");
    let ov_narrow = render_to_string(&mut app, 80, 24);
    assert!(ov_narrow.contains("身份不符，未更新"), "overview narrow missing mismatch badge:\n{ov_narrow}");

    // Quota ('3') wide (140x40) & narrow (80x24)
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let acct_wide = render_to_string(&mut app, 140, 40);
    assert!(acct_wide.contains("身份不符，未更新"), "quota wide missing mismatch badge:\n{acct_wide}");
    let acct_narrow = render_to_string(&mut app, 80, 24);
    assert!(acct_narrow.contains("身份不符，未更新"), "quota narrow missing mismatch badge:\n{acct_narrow}");
}

#[test]
fn tui_1126_fixes_ephemeral_work_rework_charts_quota_alert_and_stale_folding() {
    use delegate_tui::data::parse_snapshot_json;

    let snap_json = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-25T19:35:00Z",
        "seq": 100,
        "repos": [
            {
                "path": "/home/user/norvane",
                "runsDir": "/home/user/norvane/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261125-193000-rw-task",
                        "name": "返工测试任务",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 300,
                        "ageSeconds": 300,
                        "review": {"status": "reworking", "verdict": "REWORK", "round": 1, "reworkRounds": 1}
                    },
                    {
                        "run": "20261125-193400-cmd-task",
                        "name": "命令测试任务",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 60,
                        "ageSeconds": 60,
                        "activity": {"kind": "running_command", "cmd": "cargo test", "elapsedSeconds": 10, "label": "在跑命令：cargo test（10秒）"}
                    }
                ],
                "cleanedNotes": []
            },
            {
                "path": "/home/user/whatsapp-bridge",
                "runsDir": "/home/user/whatsapp-bridge/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261115-100000-old-wa",
                        "name": "十天前旧任务",
                        "state": "delivered",
                        "mode": "write",
                        "modelName": "neon",
                        "ageSeconds": 864000,
                        "finishedAgoSeconds": 864000,
                        "diff": {"files": 1}
                    }
                ],
                "cleanedNotes": []
            }
        ],
        "work": [
            {
                "id": "W119",
                "title": "推进链第一步",
                "repo": "/home/user/norvane",
                "repoLabel": "norvane",
                "state": "attention",
                "focus": "预合并中",
                "eta": {"focusBadge": "~03:42", "compactBadge": "~03:42", "stoppedClock": false}
            },
            {
                "id": "W120",
                "title": "推进链第二步",
                "repo": "/home/user/norvane",
                "repoLabel": "norvane",
                "state": "blocked",
                "waitOn": ["work_closed:W119"],
                "waitOnStatus": [{"condition": "work_closed:W119", "satisfied": false, "detail": "等 W119 关闭"}],
                "eta": {"focusBadge": "等W119(~04:40)", "compactBadge": "~04:40", "stoppedClock": false}
            },
            {
                "id": "R:cmd-task",
                "ephemeral": true,
                "title": "命令测试任务",
                "repo": "/home/user/norvane",
                "repoLabel": "norvane",
                "state": "active",
                "focus": "运行中 1m",
                "runs": ["20261125-193400-cmd-task"],
                "eta": {"compactBadge": "~04:00", "stoppedClock": false}
            }
        ],
        "dagQueue": [
            {"name": "agy-usage", "status": "dispatched", "repo": "/home/user/aia-skills", "runId": "20261124-040538-agy-usage"}
        ],
        "agyAccounts": {
            "active": "nova",
            "accounts": [
                {
                    "id": "nova",
                    "email": "nova@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-11-25T19:34:50Z",
                        "ok": true,
                        "ageSeconds": 10,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "windowLabel": "Weekly Limit Remaining", "remainingPct": 42.0, "resetInSeconds": 432000}
                        ]
                    },
                    "quotaEstimate": {
                        "weekly": {"pool": "Gemini Models", "status": "depletes", "alert": true, "remainingPct": 35.0, "fastMinutes": 600, "midMinutes": 660, "slowMinutes": 720, "runningCount": 1, "basis": "24h"}
                    }
                }
            ]
        },
        "analytics": {
            "byPurpose": {"write": 2540000000, "review": 631900000, "rework": 231600000, "readOnly": 89400000},
            "byModel": [{"model": "neon", "tokens": 3492900000}],
            "daily7d": [
                {"ymd": "2026-11-20", "date": "11-20", "mergedCount": 12, "medianMergeSecs": 12780, "totalChains": 12, "firstRoundPass": 12, "firstRoundPassPct": 100},
                {"ymd": "2026-11-21", "date": "11-21", "mergedCount": 18, "medianMergeSecs": 5580, "totalChains": 18, "firstRoundPass": 10, "firstRoundPassPct": 55}
            ]
        },
        "eta": {
            "wave": {"activeCount": 2, "runningCount": 2, "queuedCount": 0, "blockedCount": 0, "earliestP50Clock": "03:42", "waveP50Clock": "04:00", "blockers": []},
            "work": {"writeChains": 2, "depth": 2, "devWallRange": "1.2–2.0h", "earliestFinishP50Clock": "04:40", "deferredCount": 5, "earliestDeferredClock": "09:12", "ownerBlocked": [], "blockers": []}
        }
    }"#;

    let snap = parse_snapshot_json(snap_json, Some(Path::new("/home/user")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/user/norvane"), 5);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));

    // 1. Merged Work tab ('2'):
    //    - unregistered running tasks (`rw-task` & `cmd-task`, deduplicated from ephemeral `R:cmd-task`)
    //      auto-expand in the 「未登记」 fold at the bottom, showing `跑命令` untruncated and `返工1轮` without English REWORK;
    //    - quota depletion stays out of top alert strip (keeps `3 额度(!)` badge);
    //    - dispatched queue folds by default;
    //    - registered work items (`W119`, `W120`) show `2 工作(2)`, merged wait sentence, and advancing ETA (~04:40).
    let work = render_to_string(&mut app, 180, 40);
    assert!(work.contains("2 工作(2)"), "work tab count should exclude ephemeral R: row:\n{work}");
    assert!(!work.contains("R:cmd-task"), "ephemeral R: row should not duplicate unregistered runs:\n{work}");
    assert!(work.contains("未登记"), "unregistered fold missing:\n{work}");
    assert!(work.contains("跑命令"), "expected full 跑命令:\n{work}");
    assert!(work.contains("返工1轮"), "expected Chinese rework badge:\n{work}");
    assert!(!work.contains("REWORK"), "English REWORK must not appear:\n{work}");
    assert!(
        !work.contains("▲ 告警"),
        "quota depletion must not render top alert strip:\n{work}"
    );
    assert!(work.contains("3 额度(!)"), "quota tab badge missing:\n{work}");
    assert!(work.contains("等 W119 关闭 (~04:40)"), "wait text must be merged into one phrase:\n{work}");
    assert!(!work.contains("等 W119 关闭 等W119"), "duplicate wait phrase:\n{work}");
    assert!(work.contains("活跃链预计 04:40"), "advancing ETA missing:\n{work}");
    assert!(work.contains("历史已派 1 条"), "dispatched-only queue should label 历史已派 and fold by default:\n{work}");
    assert!(!work.contains("续派队列 1 条"), "dispatched-only queue must not be labeled 续派队列:\n{work}");
    assert!(!work.contains("已派 agy-usage"), "dispatched entry should be hidden while folded:\n{work}");

    // With show_all = true (`--all`), dispatched queue expands and stale unregistered run is also present.
    app.show_all = true;
    app.rebuild_work_rows(None);
    let work_all = render_to_string(&mut app, 180, 40);
    assert!(work_all.contains("agy-usage"), "show_all should reveal dispatched queue:\n{work_all}");
    assert!(work_all.contains("十天前旧任务"), "unregistered group should include older unregistered run:\n{work_all}");

    // 2. Quota tab ('3'): horizontal Token Distribution bars + horizontal 7d efficiency bars, zero `m█`/`%█` collision,
    //    and account-page depletion reminder remains visible!
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let quota = render_to_string(&mut app, 180, 45);
    assert!(!quota.contains("▲ 告警"), "quota tab must not show top alert strip:\n{quota}");
    assert!(quota.contains("用完"), "quota tab must still show depletion reminder:\n{quota}");
    assert!(quota.contains("近 7 天 Token 分布") && quota.contains("3.49B"), "{quota}");
    assert!(quota.contains("写任务") && quota.contains("72%"), "{quota}");
    assert!(quota.contains("自动审查") && quota.contains("18%"), "{quota}");
    assert!(quota.contains("退回返工") && quota.contains("6%"), "{quota}");
    assert!(quota.contains("只读侦察") && quota.contains("2%"), "{quota}");
    assert!(quota.contains("213m"), "{quota}");
    assert!(!quota.contains("213m█"), "value must not collide with bar block:\n{quota}");
    assert!(!quota.contains("█100%█"), "percent must not collide with bar block:\n{quota}");
}

#[test]
fn overview_five_cards_dynamic_height_and_recent_deliveries_180x50_and_100x30() {
    use delegate_tui::data::parse_snapshot_json;

    // 1. Empty attention & empty running -> both compress to 3 lines, donating height to work chains & recentDeliveries
    let mut work_items = Vec::new();
    for i in 1..=14 {
        work_items.push(format!(
            r#"{{"id":"W{i:03}","title":"推进任务 {i:02}","repo":"/home/dev/demo-api","repoLabel":"demo-api","state":"ready","focus":"可派发"}}"#
        ));
    }
    let mut deliveries = Vec::new();
    for i in 1..=12 {
        let hh = 2 + (i / 2);
        let mm = (i % 2) * 30;
        deliveries.push(format!(
            r#"{{"run":"20261126-{hh:02}{mm:02}00-deliv-{i}","name":"已清理交付-{i:02}","repo":"demo-api","sourceRoot":"/home/dev/demo-api","appliedAt":"2026-11-26T{hh:02}:{mm:02}:00Z","appliedEpoch":{},"appliedHead":"abcdef123456","changesFiles":3,"added":45,"deleted":12,"elapsedSeconds":720,"rounds":1,"conclusion":"已完成清理后交付回归验证-{i:02}","cleaned":true}}"#,
            1795572000 + i * 1800
        ));
    }
    let raw = format!(
        r#"{{
            "schemaVersion": 1,
            "generatedAt": "2026-11-26T10:00:00Z",
            "seq": 200,
            "repos": [],
            "work": [{}],
            "events": [],
            "lane": {{}},
            "dagQueue": [],
            "merges": [],
            "candidates": [],
            "recentDeliveries": [{}]
        }}"#,
        work_items.join(","),
        deliveries.join(",")
    );

    let snap = parse_snapshot_json(&raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);

    // Default tab is Overview ('1')
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let screen180 = render_to_string(&mut app, 180, 50);
    assert_lines_fit_width(&screen180, 180);
    // Healthy state: NO alert strip line
    assert!(!screen180.contains("▲ 告警"), "healthy state must not render alert strip:\n{screen180}");
    // Empty attention compresses to 1-line green strip & empty running shows idle hint
    assert!(screen180.contains("需要关注：等你 0 · 待主控 0"), "{screen180}");
    assert!(screen180.contains("空闲 · 无在跑或排队运行"), "{screen180}");
    // Work chain card sits at top-left primary slot and shows work items cleanly
    let pos_work = screen180.find("工作表推进链").expect("work chain card");
    let pos_run = screen180.find("正在运行与波次预估").expect("running card");
    let pos_deliv = screen180.find("最近交付").expect("deliveries card");
    assert!(pos_work < pos_run && pos_run < pos_deliv, "left column order must be WorkChains -> Running -> Deliveries:\n{screen180}");
    assert!(screen180.contains("W001") && screen180.contains("W012"), "work chain card should show active work items:\n{screen180}");
    // Cleaned deliveries appear in bottom-left card with formatted time (NOT "-"), diff stats, and conclusion!
    assert!(screen180.contains("已清理交付-01") && screen180.contains("已清理交付-08"), "recentDeliveries missing:\n{screen180}");
    assert!(screen180.contains("3f +45/-12 · 12m · 1轮"), "delivery diff/duration/rounds missing:\n{screen180}");
    assert!(screen180.contains("已完成清理后交付回归验证-01"), "delivery conclusion missing:\n{screen180}");
    assert!(screen180.contains("合入 abcdef1"), "delivery commit hash missing:\n{screen180}");
    let deliv_line = screen180
        .lines()
        .find(|l| l.contains("已清理交付-01"))
        .expect("delivery row");
    assert!(!deliv_line.contains("│ -     demo-api"), "delivery time degraded to '-':\n{deliv_line}");

    // Compact height (180x18): overflow scrolls inside the card and shows 1-N/Total indicator
    let screen_short = render_to_string(&mut app, 180, 18);
    assert_lines_fit_width(&screen_short, 180);
    assert!(screen_short.contains("/14 "), "overflow work chain card must display scroll indicator 1-N/14:\n{screen_short}");

    // Narrow 100x30: single-column flow, every line fits within 100 cols
    let screen100 = render_to_string(&mut app, 100, 30);
    assert_lines_fit_width(&screen100, 100);
    assert!(screen100.contains("1总览"), "{screen100}");
    assert!(screen100.contains("▸ 需要关注"), "{screen100}");
}

#[test]
fn global_alert_strip_silent_when_healthy_and_visible_across_all_4_tabs_on_p0_p1() {
    use delegate_tui::data::parse_snapshot_json;

    // 1. Healthy state -> 0-row alert strip on all 4 tabs
    let healthy_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-26T00:00:00Z",
        "seq": 1,
        "repos": [],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let healthy_snap = parse_snapshot_json(healthy_raw, None, None).unwrap();
    let mut healthy_app = App::new(healthy_snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    for key in ['1', '2', '3', '4'] {
        healthy_app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        let s = render_to_string(&mut healthy_app, 140, 30);
        assert!(!s.contains("▲ 告警"), "healthy tab '{key}' must not render alert strip:\n{s}");
    }

    // 2. P0 liveDrifted + P0 premerge conflict + P1 stalled controller pending >= 30m
    //    (quota depletion + <15% low quota are ALSO present, and must NOT enter the top alert strip).
    let alert_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-26T00:00:00Z",
        "seq": 2,
        "repos": [{
            "path": "/home/dev/demo-api",
            "runs": [
                {
                    "run": "20261125-235000-conflict",
                    "name": "conflict-run",
                    "state": "delivered",
                    "mode": "write",
                    "ageSeconds": 600,
                    "finishedAgoSeconds": 600,
                    "premerge": {"status": "conflict", "conflicts": ["src/main.rs"]}
                },
                {
                    "run": "20261125-230000-stalled-ctrl",
                    "name": "stalled-ctrl",
                    "state": "delivered",
                    "mode": "write",
                    "ageSeconds": 3600,
                    "finishedAgoSeconds": 3600
                }
            ],
            "cleanedNotes": []
        }],
        "agyAccounts": {
            "active": "alpha",
            "liveDrifted": true,
            "accounts": [{
                "id": "alpha",
                "email": "alpha@example.test",
                "active": true,
                "quota": {
                    "fetchedAt": "2026-11-26T00:00:00Z",
                    "ok": true,
                    "ageSeconds": 30,
                    "entries": [
                        {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 12.0, "resetInSeconds": 14400}
                    ]
                },
                "quotaEstimate": {
                    "fiveHour": {"pool": "Gemini Models", "status": "depletes", "alert": true, "remainingPct": 12.0, "fastMinutes": 60, "midMinutes": 72, "slowMinutes": 80, "runningCount": 1, "basis": "30m"}
                }
            }]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let alert_snap = parse_snapshot_json(alert_raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut alert_app = App::new(alert_snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);

    // All 4 tabs at 160x36 show 2-line global alert strip (with + 另有 1 条 for the 3rd alert)
    for key in ['1', '2', '3', '4'] {
        alert_app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        let s = render_to_string(&mut alert_app, 160, 36);
        assert_lines_fit_width(&s, 160);
        assert!(s.contains("▲ 告警(3)"), "tab '{key}' missing alert strip:\n{s}");
        assert!(
            s.contains("额度·登录态漂移") && s.contains("冲突"),
            "tab '{key}' missing P0 alerts:\n{s}"
        );
        assert!(
            !s.contains("额度·需手动切号") && !s.contains("额度偏低·需手动切号"),
            "tab '{key}' must not include quota depletion/low in top alert strip:\n{s}"
        );
        assert!(s.contains("+ 另有 1 条"), "tab '{key}' missing overflow count:\n{s}");
    }

    // Narrow 100x30 compresses alert strip to 1 line and fits width 100
    alert_app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let s100 = render_to_string(&mut alert_app, 100, 30);
    assert_lines_fit_width(&s100, 100);
    assert!(s100.contains("▲ 告警(3)") && s100.contains("+另有2条"), "narrow 100-col alert strip:\n{s100}");

    // 3. Quota depletion + <15% low quota alone -> NO top alert strip on Overview or Quota tab,
    //    while `3 额度(!)` badge and `3 额度` page reminders stay intact.
    let quota_only_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-26T00:00:00Z",
        "seq": 3,
        "repos": [],
        "agyAccounts": {
            "active": "nova-main",
            "liveDrifted": false,
            "accounts": [{
                "id": "nova-main",
                "email": "nova@example.test",
                "active": true,
                "quota": {
                    "fetchedAt": "2026-11-26T00:00:00Z",
                    "ok": true,
                    "ageSeconds": 30,
                    "entries": [
                        {"pool": "Gemini Models", "window": "weekly", "remainingPct": 63.0, "resetInSeconds": 432000},
                        {"pool": "Claude/GPT", "window": "fiveHour", "remainingPct": 11.0, "resetInSeconds": 10800}
                    ]
                },
                "quotaEstimate": {
                    "weekly": {"pool": "Gemini Models", "status": "depletes", "alert": true, "remainingPct": 38.0, "fastMinutes": 720, "midMinutes": 780, "slowMinutes": 840, "runningCount": 1, "basis": "24h"},
                    "pools": [
                        {"pool": "Gemini Models", "tier": "yellow", "weekly": {"pool": "Gemini Models", "status": "depletes", "alert": true, "remainingPct": 38.0, "fastMinutes": 720, "midMinutes": 780, "slowMinutes": 840, "runningCount": 1, "basis": "24h"}}
                    ]
                }
            }]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let quota_only_snap = parse_snapshot_json(quota_only_raw, None, None).unwrap();
    let mut quota_only_app = App::new(quota_only_snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    quota_only_app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_no_banner = render_to_string(&mut quota_only_app, 180, 50);
    assert_lines_fit_width(&ov_no_banner, 180);
    assert!(
        !ov_no_banner.contains("▲ 告警"),
        "quota depletion/low alone must not trigger top alert strip:\n{ov_no_banner}"
    );
    assert!(ov_no_banner.contains("3 额度(!)"), "3 额度(!) badge must stay:\n{ov_no_banner}");
    assert!(ov_no_banner.contains("用完"), "overview quota card hint must stay:\n{ov_no_banner}");

    quota_only_app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let tab3_reminder = render_to_string(&mut quota_only_app, 180, 50);
    assert_lines_fit_width(&tab3_reminder, 180);
    assert!(!tab3_reminder.contains("▲ 告警"), "tab 3 must not show top alert strip:\n{tab3_reminder}");
    assert!(
        tab3_reminder.contains("⚠ 周 ~13h") && tab3_reminder.contains("用完"),
        "tab 3 must keep depletion reminder:\n{tab3_reminder}"
    );
    if std::env::var("PRINT_TUI_SNAPSHOTS").as_deref() == Ok("1") {
        println!("\n=== OVERVIEW_NO_QUOTA_BANNER 180x50 ===\n{ov_no_banner}");
        println!("\n=== QUOTA_TAB_REMINDER 180x50 ===\n{tab3_reminder}");
    }

    // 4. identityMismatch alone still triggers the top P0 alert strip.
    let mismatch_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-26T00:00:00Z",
        "seq": 4,
        "repos": [],
        "agyAccounts": {
            "active": "alpha",
            "liveDrifted": false,
            "accounts": [{
                "id": "alpha",
                "email": "alpha@example.test",
                "active": true,
                "quota": {
                    "fetchedAt": "2026-11-26T00:00:00Z",
                    "ok": false,
                    "identityMismatch": true,
                    "ageSeconds": 30,
                    "entries": []
                }
            }]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let mismatch_snap = parse_snapshot_json(mismatch_raw, None, None).unwrap();
    let mut mismatch_app = App::new(mismatch_snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    mismatch_app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let ov_mismatch = render_to_string(&mut mismatch_app, 140, 30);
    assert!(
        ov_mismatch.contains("▲ 告警(1)") && ov_mismatch.contains("额度·身份不匹配"),
        "identityMismatch must still enter top alert strip:\n{ov_mismatch}"
    );
}

#[test]
fn work_run_sub_renders_l1_card_risk_section_and_l0_fallback() {
    use delegate_tui::data::parse_snapshot_json;

    let tmp_dir = std::env::temp_dir().join(format!(
        "delegate-tui-l1-card-test-{}",
        std::process::id()
    ));
    let run_a_dir = tmp_dir.join("20261126-010000-risk-run");
    let run_b_dir = tmp_dir.join("20261126-010500-clean-run");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&run_a_dir).unwrap();
    std::fs::create_dir_all(&run_b_dir).unwrap();

    // Write L1 card.json matching exact `crates/delegate/src/card.rs` schema (`file`/`line`/`location`/`reason`, `review.conclusion`)
    std::fs::write(
        run_a_dir.join("card.json"),
        r#"{
            "schemaVersion": 1,
            "review": {
                "enabled": true,
                "status": "done",
                "verdict": "NEEDS_CONTROLLER",
                "round": 1,
                "conclusion": "改动涉及受控鉴权路径，需主控复核令牌过期逻辑"
            },
            "risks": [
                {
                    "severity": "high",
                    "severityLabel": "高",
                    "file": "crates/api/src/auth.rs",
                    "line": 88,
                    "location": "crates/api/src/auth.rs:88",
                    "rule": "auth_surface",
                    "category": "鉴权/凭证",
                    "source": "规则+审查员",
                    "reason": "时钟回拨场景未覆盖"
                }
            ]
        }"#,
    )
    .unwrap();

    // Write L1 card.json with 0 risks for run_b
    std::fs::write(
        run_b_dir.join("card.json"),
        r#"{
            "schemaVersion": 1,
            "review": {
                "enabled": true,
                "status": "done",
                "verdict": "PASS",
                "round": 1,
                "conclusion": "改动清晰无风险"
            },
            "risks": []
        }"#,
    )
    .unwrap();

    let raw = format!(
        r#"{{
            "schemaVersion": 1,
            "generatedAt": "2026-11-26T02:00:00Z",
            "seq": 30,
            "repos": [
                {{
                    "path": "/home/dev/repo-alpha",
                    "runsDir": "{}",
                    "runs": [
                        {{
                            "run": "20261126-010000-risk-run",
                            "name": "risk-run",
                            "state": "delivered",
                            "mode": "write",
                            "modelName": "neon",
                            "ageSeconds": 600,
                            "finishedAgoSeconds": 600,
                            "accept": {{"ok": true, "command": "cargo test"}},
                            "review": {{"status": "done", "verdict": "NEEDS_CONTROLLER", "round": 1, "needsAttention": true}},
                            "card": {{"riskTotal": 1, "riskByCategory": [{{"category": "鉴权/凭证", "count": 1}}], "fastForward": null}}
                        }},
                        {{
                            "run": "20261126-010300-l0-only",
                            "name": "l0-only-run",
                            "state": "delivered",
                            "mode": "write",
                            "modelName": "neon",
                            "ageSeconds": 420,
                            "finishedAgoSeconds": 420,
                            "accept": {{"ok": true, "command": "cargo test"}},
                            "card": {{"riskTotal": 2, "riskByCategory": [{{"category": "鉴权/凭证", "count": 1}}, {{"category": "迁移/Schema", "count": 1}}], "fastForward": null}}
                        }}
                    ],
                    "cleanedNotes": []
                }},
                {{
                    "path": "/home/dev/repo-beta",
                    "runsDir": "{}",
                    "runs": [
                        {{
                            "run": "20261126-010500-clean-run",
                            "name": "clean-run",
                            "state": "delivered",
                            "mode": "write",
                            "modelName": "neon",
                            "ageSeconds": 300,
                            "finishedAgoSeconds": 300,
                            "accept": {{"ok": true, "command": "cargo test"}},
                            "review": {{"status": "done", "verdict": "PASS", "round": 1}},
                            "card": {{"riskTotal": 0, "riskByCategory": [], "fastForward": true}}
                        }}
                    ],
                    "cleanedNotes": []
                }}
            ],
            "work": [],
            "events": [],
            "lane": {{}},
            "dagQueue": [],
            "merges": [],
            "candidates": []
        }}"#,
        tmp_dir.display(),
        tmp_dir.display()
    );

    let snap = parse_snapshot_json(&raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/repo-alpha"), 5);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    // Work tab ('2'); no registered work items -> 「未登记」 auto-expands chronologically:
    // risk-run (01:00:00) -> l0-only-run (01:03:00) -> clean-run (01:05:00).
    // Initial selection automatically lands on the first RunSub (`risk-run`).

    // 1. Selected RunSub (`risk-run`) reads card.json on demand and renders L1 risk section in right pane.
    let risk_view = render_to_string(&mut app, 180, 38);
    assert_lines_fit_width(&risk_view, 180);
    assert!(risk_view.contains("未登记 3 条"), "{risk_view}");
    assert!(risk_view.contains("审查卡"), "{risk_view}");
    assert!(risk_view.contains("crates/api/src/auth.rs:88"), "L1 card file:line risk missing:\n{risk_view}");
    assert!(risk_view.contains("时钟回拨场景未覆盖"), "{risk_view}");
    assert!(risk_view.contains("改动涉及受控鉴权路径"), "L1 review.conclusion missing:\n{risk_view}");

    // 2. Move down to l0-only-run (01:03:00, no card.json on disk, only real L0 riskTotal/riskByCategory)
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let l0_detail = render_to_string(&mut app, 180, 38);
    assert!(l0_detail.contains("审查卡摘要 (L0)"), "{l0_detail}");
    assert!(l0_detail.contains("命中 2 项风险"), "L0 riskTotal must not fall back to 0:\n{l0_detail}");
    assert!(l0_detail.contains("鉴权/凭证 1、迁移/Schema 1"), "L0 riskByCategory summary missing:\n{l0_detail}");
    assert!(!l0_detail.contains("✓ 0 风险项"), "L0 with riskTotal=2 must not show 0 risks:\n{l0_detail}");

    // 3. Move down to clean-run (01:05:00, 0 risks) -> shows ✓ 0 风险项 & review.conclusion
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let clean_detail = render_to_string(&mut app, 180, 38);
    assert!(clean_detail.contains("✓ 0 风险项"), "0-risk card should show ✓ 0 风险项:\n{clean_detail}");
    assert!(clean_detail.contains("改动清晰无风险"), "clean-run review.conclusion missing:\n{clean_detail}");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn remote_exec_cross_repo_and_reply_chain_at_80_and_120_cols() {
    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedEpoch": 1795681000,
        "repos": [
            {
                "path": "/home/dev/main-app",
                "runs": [
                    {"run":"20261126-010000-distill-r1","name":"模型蒸馏架构","state":"answered","mode":"read-only","modelName":"neon","elapsedSeconds":120,"ageSeconds":3600,"caller":"session-a"},
                    {"run":"20261126-020000-distill-r2","name":"reply to 模型蒸馏架构","parent":"20261126-010000-distill-r1","state":"answered","mode":"read-only","modelName":"neon","elapsedSeconds":180,"ageSeconds":2400,"caller":"session-a"},
                    {"run":"20261126-030000-distill-r3","name":"reply to reply to 模型蒸馏架构","parent":"20261126-020000-distill-r2","chainName":"模型蒸馏架构","chainRound":3,"state":"delivered","mode":"write","modelName":"neon","elapsedSeconds":240,"ageSeconds":600,"caller":"session-a","changes":{"files":2,"added":50,"deleted":10},"authorRounds":[
                        {"round":1,"run":"20261126-010000-distill-r1","kind":"initial","path":"/home/dev/.cache/delegate/archive/20261126-010000-distill-r1/record/result.md","totalLines":42,"totalChars":1200,"current":false},
                        {"round":2,"run":"20261126-020000-distill-r2","kind":"rework","path":"/home/dev/main-app/.local/run/delegate/20261126-020000-distill-r2/round-2-result.md","totalLines":30,"totalChars":900,"current":false},
                        {"round":3,"run":"20261126-030000-distill-r3","kind":"reply","path":"/home/dev/main-app/.local/run/delegate/20261126-030000-distill-r3/result.md","totalLines":55,"totalChars":1800,"current":true}
                    ]}
                ]
            },
            {
                "path": "/home/dev/main-app/tools/rl-sim",
                "runs": [
                    {
                        "run": "20261126-031000-train-m4",
                        "name": "底盘蒸馏 M4",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "caller": "other-session-b",
                        "elapsedSeconds": 900,
                        "ageSeconds": 900,
                        "remote": {"host": "gpu-1"},
                        "remoteExec": {
                            "host": "gpu-1",
                            "active": true,
                            "running": true,
                            "queue": "remote-heavy",
                            "cmd": "uv run --frozen --extra gpu python scripts/train.py",
                            "elapsedSeconds": 420,
                            "outputTail": [
                                "epoch 10 loss=0.142",
                                "epoch 11 loss=0.118"
                            ]
                        }
                    }
                ]
            }
        ],
        "lane": {
            "maxHeavy": 4,
            "remoteMaxHeavy": 1,
            "local": [],
            "remote": [
                {"label": "/tmp/wt/train-m4: uv run --frozen --extra gpu python scripts/train.py", "running": true, "since": "2026-11-26T08:00:00Z"}
            ]
        },
        "events": [],
        "work": []
    }"#;
    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/main-app")),
    )
    .expect("snapshot parses");
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/main-app"),
        5,
    );

    // Overview tab ('1', default, 120 cols & 80 cols): shows remote run with host alias and collapsed reply chain
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov120 = render_to_string(&mut app, 120, 34);
    assert_lines_fit_width(&ov120, 120);
    assert!(ov120.contains("底盘蒸馏 M4"), "remote run missing from 120-col overview:\n{ov120}");
    assert!(ov120.contains("@gpu-1"), "remote host alias missing from 120-col overview:\n{ov120}");
    assert!(ov120.contains("模型蒸馏架构（第 3 轮）"), "collapsed reply chain missing from 120-col overview:\n{ov120}");
    assert!(!ov120.contains("reply to "), "raw reply prefix leaked in overview:\n{ov120}");

    let ov80 = render_to_string(&mut app, 80, 34);
    assert_lines_fit_width(&ov80, 80);
    assert!(ov80.contains("底盘蒸馏 M4"), "remote run missing from 80-col overview:\n{ov80}");
    assert!(ov80.contains("@gpu-1"), "remote host alias missing from 80-col overview:\n{ov80}");
    assert!(!ov80.contains("reply to "), "raw reply prefix leaked in 80-col overview:\n{ov80}");

    // Work tab ('2', 120 cols): unregistered fold auto-expands with active running remote run
    // prioritized above pending reply-chain sub-row (single current round #3); initial selection lands on the running run.
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let remote_detail_120 = render_to_string(&mut app, 120, 36);
    assert_lines_fit_width(&remote_detail_120, 120);
    let pos_running = remote_detail_120
        .find("底盘蒸馏 M4")
        .expect("remote run missing in 120-col work");
    let pos_pending = remote_detail_120
        .find("模型蒸馏架构")
        .expect("reply chain missing in 120-col work");
    assert!(
        pos_running < pos_pending,
        "running unregistered run must appear above pending runs:\n{remote_detail_120}"
    );
    assert!(
        remote_detail_120.contains("模型蒸馏架构 #3") && !remote_detail_120.contains("模型蒸馏架构 #1"),
        "left list should show only current active round #3 (not historical #1):\n{remote_detail_120}"
    );
    assert!(!remote_detail_120.contains("reply to "), "raw reply prefix leaked in work:\n{remote_detail_120}");
    assert!(remote_detail_120.contains("@gpu-1"), "remote host alias missing in 120-col work:\n{remote_detail_120}");
    assert!(remote_detail_120.contains("远端执行: @gpu-1"), "remote detail header missing:\n{remote_detail_120}");
    assert!(
        remote_detail_120.contains("scripts/") && remote_detail_120.contains("train.py"),
        "remote cmd missing:\n{remote_detail_120}"
    );
    assert!(remote_detail_120.contains("远端输出尾部 (最近 2 行)"), "remote tail header missing:\n{remote_detail_120}");
    assert!(remote_detail_120.contains("epoch 11 loss=0.118"), "remote tail content missing:\n{remote_detail_120}");

    // Work tab at 80 cols (narrow mode: left list shows @gpu-1)
    let remote_narrow_80 = render_to_string(&mut app, 80, 36);
    assert_lines_fit_width(&remote_narrow_80, 80);
    assert!(remote_narrow_80.contains("@gpu-1"), "remote host missing at 80 cols:\n{remote_narrow_80}");

    // Move down to the pending reply chain -> right detail pane shows full 3-round details with compact basename paths (no absolute path wrapping)
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let work120 = render_to_string(&mut app, 120, 36);
    assert_lines_fit_width(&work120, 120);
    assert!(work120.contains("会话轮次与各轮原文 (共 3 轮)"), "expanded reply rounds missing in detail:\n{work120}");
    assert!(work120.contains("round-2-result.md (30 行 / 900 字)"), "compact basename+stats missing in detail:\n{work120}");
    assert!(!work120.contains("/home/dev/.cache/delegate/archive"), "full absolute path must not clutter round list:\n{work120}");
    assert!(work120.contains("42 行") && work120.contains("1200 字"), "round stats missing in detail:\n{work120}");
}

#[test]
fn idle_remote_exec_does_not_shadow_review_or_activity_and_narrow_preserves_host() {
    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedEpoch": 1795681000,
        "repos": [
            {
                "path": "/home/dev/rl-sim",
                "runs": [
                    {
                        "run": "20261126-040000-reviewing-remote",
                        "name": "远端配置审查中任务",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 300,
                        "ageSeconds": 300,
                        "review": {"status": "reviewing", "round": 1, "reworkRounds": 0},
                        "activity": {"kind": "thinking", "label": "在思考"},
                        "remoteExec": {"host": "gpu-1", "active": false, "running": false}
                    },
                    {
                        "run": "20261126-040100-active-local-cmd",
                        "name": "长名字测试任务用于验证窄列保留主机别名",
                        "state": "running",
                        "mode": "write",
                        "modelName": "neon",
                        "elapsedSeconds": 180,
                        "ageSeconds": 180,
                        "activity": {"kind": "running_command", "cmd": "pytest -q", "label": "在跑命令：pytest -q"},
                        "remoteExec": {"host": "gpu-2", "active": false, "running": false}
                    }
                ]
            }
        ],
        "lane": {"maxHeavy": 4, "local": [], "remote": []},
        "events": [],
        "work": []
    }"#;
    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/rl-sim")),
    )
    .expect("snapshot parses");
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/rl-sim"),
        5,
    );

    // Overview ('1', default) at 120 cols (narrow left card, act_w == 0): preserves @gpu-2 even with long task name
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov120 = render_to_string(&mut app, 120, 30);
    assert_lines_fit_width(&ov120, 120);
    assert!(ov120.contains("[@gpu-2]"), "narrow overview dropped @gpu-2:\n{ov120}");

    // Overview at 180 cols (wide left card, act_w > 0): preserves local activity (`跑 pytest` / `在思考`) instead of shadowing with `@gpu-1`
    let ov180 = render_to_string(&mut app, 180, 30);
    assert_lines_fit_width(&ov180, 180);
    assert!(ov180.contains("在思考") || ov180.contains("pytest"), "idle remote shadowed local activity in overview:\n{ov180}");

    // Work tab ('2') at 140 cols: unregistered active runs preserve `写·审查中` and `[pytest -q]` instead of shadowing with `[@gpu-1]`
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let work140 = render_to_string(&mut app, 140, 30);
    assert_lines_fit_width(&work140, 140);
    assert!(work140.contains("写·审查中"), "idle remote shadowed review status:\n{work140}");
    assert!(!work140.contains("[@gpu-1]"), "idle remote must not render active [@gpu-1] tag:\n{work140}");
    assert!(work140.contains("pytest"), "idle remote shadowed local activity cmd:\n{work140}");
}

#[test]
fn runs_detail_renders_agy_account_switch_notice() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "seq": 10,
        "repos": [{
            "repo": "/home/dev/repo-alpha",
            "runs": [{
                "run": "20261126-155900-sticky-reply",
                "name": "粘滞续做测试",
                "state": "delivered",
                "mode": "write",
                "model": "agy/gemini-4-neon",
                "agyAccount": "beta",
                "agyAccountSwitch": {
                    "from": "alpha",
                    "to": "beta",
                    "reason": "额度已耗尽"
                }
            }]
        }],
        "agyAccounts": {
            "active": "beta",
            "liveDrifted": false,
            "accounts": []
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/repo-alpha"), 5);
    // Switch to Work tab ('2'): move from Unregistered fold header to the RunSub
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let rendered = render_to_string(&mut app, 160, 30);
    assert!(
        rendered.contains("本 run 已从 alpha 换到 beta（额度已耗尽）"),
        "detail pane should render agy account switch line:\n{rendered}"
    );
}

#[test]
fn runs_detail_and_quota_tab_render_auto_switch_and_handoff_lines() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "seq": 11,
        "repos": [{
            "repo": "/home/dev/repo-alpha",
            "runs": [{
                "run": "20261127-025500-auto-handoff",
                "name": "自动选号测试",
                "state": "delivered",
                "mode": "write",
                "model": "agy/gemini-4-neon",
                "agyAccount": "beta",
                "agyAccountSwitch": {
                    "kind": "auto",
                    "from": "alpha",
                    "to": "beta",
                    "reason": "alpha 黄档，改用绿档 beta"
                },
                "reviewAgyAccountSwitch": {
                    "kind": "handoff",
                    "from": "alpha",
                    "to": "beta",
                    "reason": "审查中额度耗尽，完整模板换号重审"
                }
            }]
        }],
        "agyAccounts": {
            "active": "alpha",
            "mode": "auto",
            "selected": "auto",
            "liveDrifted": false,
            "autoSwitch": {
                "enabled": true,
                "mode": "auto",
                "fiveHourMinPct": 30,
                "weeklyMinPct": 30,
                "refreshMinutes": 15,
                "perRunReservePct": 5,
                "poolCurrent": {"gemini": "beta", "claude_gpt": "alpha"},
                "poolSummary": {
                    "gemini": {
                        "pool": "gemini",
                        "label": "Gemini",
                        "current": "beta",
                        "selected": "beta",
                        "tier": "green",
                        "tierLabel": "绿",
                        "wouldSwitch": false,
                        "reason": "维持当前号 beta：绿档"
                    },
                    "claude_gpt": {
                        "pool": "claude_gpt",
                        "label": "Claude/GPT",
                        "current": "alpha",
                        "selected": "alpha",
                        "tier": "green",
                        "tierLabel": "绿",
                        "wouldSwitch": false,
                        "reason": "维持当前号 alpha：绿档"
                    }
                }
            },
            "accounts": [{
                "id": "alpha",
                "email": "secret-alpha@example.test",
                "active": true,
                "fileCount": 5
            }, {
                "id": "beta",
                "email": "secret-beta@example.test",
                "active": false,
                "fileCount": 5
            }]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    assert!(snap.agy_accounts.auto_switch.enabled);
    assert_eq!(snap.agy_accounts.auto_switch.refresh_minutes, 15);
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/repo-alpha"), 5);
    // Switch to Work tab ('2'): move from Unregistered fold header to the RunSub
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let runs_rendered = render_to_string(&mut app, 160, 30);
    assert!(
        runs_rendered.contains("自动选号：alpha → beta（alpha 黄档，改用绿档 beta）"),
        "detail pane should render auto switch line:\n{runs_rendered}"
    );
    assert!(
        runs_rendered.contains("审查换号重审：alpha → beta（审查中额度耗尽，完整模板换号重审）"),
        "detail pane should render reviewer handoff line:\n{runs_rendered}"
    );
    assert!(!runs_rendered.contains("secret-alpha@example.test"));

    // Tab 3 (`3 额度`): in auto mode, default selection lands on the `auto` row!
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let quota_rendered = render_to_string(&mut app, 180, 32);
    assert!(
        quota_rendered.contains("★ 自动") && quota_rendered.contains("auto"),
        "quota tab should show active auto row:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("Gemini→beta(绿)") && quota_rendered.contains("Claude/GPT→alpha(绿)"),
        "auto row should show pool pointers and tiers:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("Gemini：下次新会话 → beta（绿档）")
            && quota_rendered.contains("Claude/GPT：下次新会话 → alpha（绿档）"),
        "auto detail pane should show next-session target per pool without pointer jargon:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("维持当前号 beta：绿档"),
        "auto detail pane should show pool reason:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("委派层：auto 多号并发负载均衡（池内 2 个可用 · 当前并发 0）"),
        "auto detail pane should show mode & concurrency summary:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("策略：优先绿档且在跑最少号；同并发绿档 5h 差≥15% 选余量更高号；续作粘原号"),
        "auto detail pane should explain load-balance policy:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("档位：绿 5h≥30% 且 7d≥30% · 写手预扣 5% · 刷新 ≥15m"),
        "auto detail pane should show tier thresholds:\n{quota_rendered}"
    );
    assert!(
        quota_rendered.contains("主控层（~/.gemini）：")
            && quota_rendered.contains("独立于委派池；选中具体账号按 m 切换主控登录"),
        "auto detail pane should show host login layer at bottom:\n{quota_rendered}"
    );
    assert!(
        !quota_rendered.contains("实盘")
            && !quota_rendered.contains("当前指针")
            && !quota_rendered.contains("手动 agy 默认号")
            && !quota_rendered.contains("本机手动默认")
            && !quota_rendered.contains("备用"),
        "auto mode quota tab must not show legacy jargon:\n{quota_rendered}"
    );

    // Pressing `u` or `a` on the `auto` row when already in auto mode toasts without opening modal.
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    assert_eq!(app.overlay, delegate_tui::app::Overlay::None);
    assert_eq!(
        app.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("委派当前已是 auto 负载均衡")
    );
    // Moving to a slot and pressing `u` opens the delegation-only confirm modal.
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    let modal = render_to_string(&mut app, 130, 30);
    assert!(modal.contains("确认切换委派账号（不影响主控）"), "{modal}");
    assert!(!modal.contains("实盘"), "{modal}");
    let act = app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(
        act,
        delegate_tui::app::AppAction::SwitchAgyAccount("alpha".to_string())
    );
}

#[test]
fn overview_renders_line_stats_card_wide_and_narrow_and_survives_snapshot_refresh() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_line_stats_json;

    let raw = r#"{
        "windows": [
            {
                "key": "24h",
                "label": "24 小时",
                "total": {"added": 1940, "deleted": 438, "churn": 2378},
                "byCategory": {
                    "code": {"total": {"added": 1204, "deleted": 310, "churn": 1514}},
                    "test": {"total": {"added": 640, "deleted": 88, "churn": 728}},
                    "docs": {"total": {"added": 96, "deleted": 40, "churn": 136}}
                },
                "delegatedSharePct": 82.0,
                "linesPerMillionTokens": 35.0
            },
            {
                "key": "7d",
                "label": "7 天",
                "total": {"added": 14808, "deleted": 4667, "churn": 19475},
                "byCategory": {
                    "code": {"total": {"added": 9876, "deleted": 3402, "churn": 13278}},
                    "test": {"total": {"added": 4120, "deleted": 960, "churn": 5080}},
                    "docs": {"total": {"added": 812, "deleted": 305, "churn": 1117}}
                },
                "delegatedSharePct": 77.0,
                "linesPerMillionTokens": 41.0
            }
        ],
        "daily7d": [
            {"date": "2026-11-20", "added": 500, "deleted": 100, "churn": 600},
            {"date": "2026-11-21", "added": 1200, "deleted": 300, "churn": 1500},
            {"date": "2026-11-22", "added": 0, "deleted": 0, "churn": 0},
            {"date": "2026-11-23", "added": 2100, "deleted": 400, "churn": 2500},
            {"date": "2026-11-24", "added": 800, "deleted": 200, "churn": 1000},
            {"date": "2026-11-25", "added": 400, "deleted": 100, "churn": 500},
            {"date": "2026-11-26", "added": 1940, "deleted": 438, "churn": 2378}
        ],
        "errors": []
    }"#;
    let ls = parse_line_stats_json(raw).unwrap();
    let mut app = make_sample_app();
    app.snapshot.line_stats = Some(ls.clone());
    app.last_fingerprint = app.snapshot.data_fingerprint();
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);

    // Wide overview (right column card)
    let wide = render_to_string(&mut app, 150, 44);
    assert_lines_fit_width(&wide, 150);
    assert!(wide.contains("代码量"), "{wide}");
    assert!(wide.contains("暂无仓库代码量统计"), "{wide}");
    assert!(wide.contains("改动") && wide.contains("近 7 天日均 +1.4k"), "{wide}");
    assert!(wide.contains("委派 77%") && wide.contains("41 行/M tok"), "{wide}");

    // Narrow overview (single-column flow)
    let narrow = render_to_string(&mut app, 80, 48);
    assert_lines_fit_width(&narrow, 80);
    assert!(narrow.contains("▸ 代码量"), "{narrow}");
    assert!(narrow.contains("改动") && narrow.contains("近 7 天日均 +1.4k"), "{narrow}");

    // Applying a new AppSnapshot (whose line_stats is None) preserves existing line_stats.
    let mut next_snap = app.snapshot.clone();
    next_snap.line_stats = None;
    app.apply_snapshot(next_snap, false);
    assert_eq!(app.snapshot.line_stats.as_ref(), Some(&ls));
}

#[test]
fn overview_renders_code_size_card_gate_states_under_over_and_unconfigured() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_line_stats_json;

    let mut app = make_sample_app();

    // Three fictional repos covering all three gate states:
    // 1) demo-core: within budget (code 542,400 <= 540,000 + 60,000 = 600,000; remaining 57,600 -> 57.6k)
    // 2) demo-tools: exceeded budget (code 62,345 > 50,000 + 5,000 = 55,000; need trim 62,345 - 50,000 = 12,345 -> 12.3k)
    // 3) demo-new: unconfigured (no sizeBudget -> shows `delegate lines baseline` prompt)
    let raw = r#"{
        "totalLines": {
            "total": 755445,
            "code": 618945,
            "test": 123500,
            "docs": 13000,
            "byRepo": [
                {
                    "repo": "demo-core",
                    "path": "/tmp/demo-core",
                    "head": "aaa111",
                    "total": 664400,
                    "code": 542400,
                    "test": 112000,
                    "docs": 10000,
                    "sizeBudget": {
                        "prodBaseline": 540000,
                        "prodAllowance": 60000
                    }
                },
                {
                    "repo": "demo-tools",
                    "path": "/tmp/demo-tools",
                    "head": "bbb222",
                    "total": 72545,
                    "code": 62345,
                    "test": 8400,
                    "docs": 1800,
                    "sizeBudget": {
                        "prodBaseline": 50000,
                        "prodAllowance": 5000
                    }
                },
                {
                    "repo": "demo-new",
                    "path": "/tmp/demo-new",
                    "head": "ccc333",
                    "total": 18500,
                    "code": 14200,
                    "test": 3100,
                    "docs": 1200,
                    "sizeBudget": null
                }
            ],
            "dailyTotals": [
                {"date": "2026-11-26", "total": 753000, "code": 617000, "test": 123000, "docs": 13000},
                {"date": "2026-11-27", "total": 755445, "code": 618945, "test": 123500, "docs": 13000}
            ]
        },
        "windows": [
            {
                "key": "24h",
                "label": "24 小时",
                "total": {"added": 3120, "deleted": 870, "churn": 3990},
                "byCategory": {
                    "code": {"total": {"added": 2000, "deleted": 600, "churn": 2600}},
                    "test": {"total": {"added": 900, "deleted": 200, "churn": 1100}},
                    "docs": {"total": {"added": 220, "deleted": 70, "churn": 290}}
                },
                "delegatedSharePct": 85.0,
                "linesPerMillionTokens": 42.0
            },
            {
                "key": "7d",
                "label": "7 天",
                "total": {"added": 14808, "deleted": 4667, "churn": 19475},
                "byCategory": {
                    "code": {"total": {"added": 9876, "deleted": 3402, "churn": 13278}},
                    "test": {"total": {"added": 4120, "deleted": 960, "churn": 5080}},
                    "docs": {"total": {"added": 812, "deleted": 305, "churn": 1117}}
                },
                "delegatedSharePct": 77.0,
                "linesPerMillionTokens": 41.0
            }
        ],
        "daily7d": [],
        "errors": []
    }"#;
    let ls = parse_line_stats_json(raw).unwrap();
    app.snapshot.line_stats = Some(ls);
    app.last_fingerprint = app.snapshot.data_fingerprint();

    // 1. Overview wide: compact 1-row per repo, exceeded gate in red, unconfigured omits redundant baseline prompt
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Overview);
    let wide = render_to_string(&mut app, 150, 48);
    assert_lines_fit_width(&wide, 150);
    assert!(wide.contains("代码量"), "{wide}");
    // Within budget (compact 1 row with inline remaining)
    assert!(wide.contains("demo-core") && wide.contains("542k") && wide.contains("测112k") && wide.contains("文10k") && wide.contains("剩57.6k"), "{wide}");
    // Exceeded budget (N = 62,345 - 50,000 = 12,345 -> 12.3k)
    assert!(wide.contains("demo-tools") && wide.contains("62.3k") && wide.contains("测8.4k") && wide.contains("文1.8k"), "{wide}");
    assert!(wide.contains("⚠ 需要整理 12.3k 行（超门禁线 55k，基线 50k）"), "{wide}");
    // Unconfigured: compact 1 row, NO repetitive `未设门禁 · delegate lines baseline`
    assert!(wide.contains("demo-new") && wide.contains("14.2k") && wide.contains("测3.1k") && wide.contains("文1.2k"), "{wide}");
    assert!(!wide.contains("未设门禁 · delegate lines baseline"), "redundant unconfigured prompt must be removed:\n{wide}");
    // Secondary change line at bottom
    assert!(wide.contains("改动  近 7 天日均 +1.4k · 委派 77% · 41 行/M tok"), "{wide}");

    // 2. Overview narrow: single-column flow also renders compact rows & exceeded gate cleanly
    let narrow = render_to_string(&mut app, 80, 56);
    assert_lines_fit_width(&narrow, 80);
    assert!(narrow.contains("▸ 代码量"), "{narrow}");
    assert!(narrow.contains("剩57.6k"), "{narrow}");
    assert!(narrow.contains("⚠ 需要整理 12.3k 行"), "{narrow}");
    assert!(!narrow.contains("未设门禁"), "{narrow}");
    assert!(narrow.contains("改动  近 7 天日均 +1.4k"), "{narrow}");

    // 3. Compact narrow width fits without overflow
    let compact = render_to_string(&mut app, 36, 56);
    assert_lines_fit_width(&compact, 36);
    assert!(compact.contains("demo-core") && compact.contains("demo-new"), "{compact}");
}

#[test]
fn quota_tab_and_pulse_render_rate_shift_fact_line_without_alert() {
    use delegate_tui::app::{AppAction, ViewTab};
    use delegate_tui::data::parse_snapshot_json;

    let make_snap = |shifts_json: &str, multi_account: bool| {
        let accounts_json = if multi_account {
            r#"[{
                "id": "acct-alpha",
                "active": true,
                "quota": {
                    "ok": true,
                    "ageSeconds": 60,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "weekly",
                        "remainingPct": 70.0,
                        "resetInSeconds": 259200
                    }]
                }
            }, {
                "id": "acct-beta",
                "active": false,
                "quota": {
                    "ok": true,
                    "ageSeconds": 60,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "weekly",
                        "remainingPct": 80.0,
                        "resetInSeconds": 259200
                    }]
                }
            }]"#
        } else {
            r#"[{
                "id": "acct-alpha",
                "active": true,
                "quota": {
                    "ok": true,
                    "ageSeconds": 60,
                    "entries": [{
                        "pool": "Gemini Models",
                        "window": "weekly",
                        "remainingPct": 70.0,
                        "resetInSeconds": 259200
                    }]
                }
            }]"#
        };
        let raw = format!(
            r#"{{
                "seq": 12,
                "repos": [],
                "work": [],
                "events": [{{
                    "seq": 12,
                    "at": "2026-11-28T01:00:00Z",
                    "run": "",
                    "repo": "",
                    "kind": "quota_rate_shift",
                    "summary": "费率漂移：acct-alpha Gemini(周额度) 3.04M→2.00M/1%（降为1/1.52 · agy 1.5.16→1.5.17；可能含本机未记录的用量）"
                }}],
                "lane": {{}},
                "dagQueue": [],
                "merges": [],
                "candidates": [],
                "agyAccounts": {{
                    "active": "acct-alpha",
                    "liveDrifted": false,
                    "accounts": {accounts_json},
                    "rateShifts": {shifts_json}
                }}
            }}"#
        );
        parse_snapshot_json(&raw, None, None).expect("snapshot parses")
    };

    // 1. Unacked single-account shift: NO top alert banner, NO `4 额度(!)` badge,
    //    only a muted fact line on the Quota tab without `⚠`.
    let snap = make_snap(
        r#"[{
            "account": "acct-alpha",
            "pool": "gemini",
            "poolLabel": "Gemini",
            "window": "weekly",
            "windowLabel": "周额度",
            "baselineRate": 3040000.0,
            "currentRate": 2000000.0,
            "ratio": 1.52,
            "acked": false
        }]"#,
        false,
    );
    assert_eq!(snap.agy_accounts.rate_shifts.len(), 1);
    assert!(!snap.effective_pulse().quota_alert, "rate shift must not light up quota badge");
    assert!(snap.effective_alerts().is_empty(), "rate shift must stay out of top alert banner");
    assert_eq!(snap.events[0].kind_badge(), "费率");

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/tmp/demo"),
        5,
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let overview = render_to_string(&mut app, 150, 36);
    assert!(
        !overview.contains("▲ 告警") && !overview.contains("费率漂移"),
        "overview/top alert bar must not show rate shift:\n{overview}"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);

    let wide = render_to_string(&mut app, 150, 36);
    assert_lines_fit_width(&wide, 150);
    assert!(!wide.contains("▲ 告警"), "alert strip must be absent:\n{wide}");
    assert!(!wide.contains("3 额度(!)"), "badge must not light up:\n{wide}");
    assert!(
        wide.contains("费率变化：acct-alpha Gemini 周额度 3.04M→2.00M/1%（近 24h 对比 7 天）"),
        "quota tab should show clean fact line:\n{wide}"
    );
    assert!(
        !wide.contains("⚠ 费率"),
        "quota tab fact line must not include warning icon:\n{wide}"
    );
    assert!(
        wide.contains("c 确认费率"),
        "footer should advertise ack key `c` when selected row has unacked shift:\n{wide}"
    );

    let narrow = render_to_string(&mut app, 80, 30);
    assert_lines_fit_width(&narrow, 80);
    assert!(
        narrow.contains("费率变化：acct-alpha Gemini 周额度 3.04M→2.00M/1%"),
        "narrow quota tab should show clean fact line:\n{narrow}"
    );
    assert!(narrow.contains("c确认费率"), "narrow footer should advertise ack key:\n{narrow}");

    // Pressing `c` on selected account emits AckQuotaRateShift for that account.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::AckQuotaRateShift(Some("acct-alpha".to_string()))
    );

    // 2. Multi-account unacked shifts: single line appends `等 2 号`; `a` on auto row acks all.
    let snap_multi = make_snap(
        r#"[{
            "account": "acct-alpha",
            "pool": "gemini",
            "poolLabel": "Gemini",
            "window": "weekly",
            "windowLabel": "周额度",
            "baselineRate": 3040000.0,
            "currentRate": 2000000.0,
            "ratio": 1.52,
            "acked": false
        }, {
            "account": "acct-beta",
            "pool": "gemini",
            "poolLabel": "Gemini",
            "window": "weekly",
            "windowLabel": "周额度",
            "baselineRate": 3000000.0,
            "currentRate": 1500000.0,
            "ratio": 2.0,
            "acked": false
        }]"#,
        true,
    );
    app.apply_snapshot(snap_multi, true);
    let multi_wide = render_to_string(&mut app, 150, 36);
    assert!(
        multi_wide.contains("费率变化：acct-alpha Gemini 周额度 3.04M→2.00M/1%（近 24h 对比 7 天） 等 2 号"),
        "multi-account shift line should append 等 2 号:\n{multi_wide}"
    );
    // Navigate down to `auto` row (acct-alpha -> acct-beta -> auto).
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::AckQuotaRateShift(None)
    );

    // 3. After ack: folded as `已确认 1 条` (no standalone drift line), expandable with `e`.
    let snap_acked = make_snap(
        r#"[{
            "account": "acct-alpha",
            "pool": "gemini",
            "poolLabel": "Gemini",
            "window": "weekly",
            "windowLabel": "周额度",
            "baselineRate": 3040000.0,
            "currentRate": 2000000.0,
            "ratio": 1.52,
            "acked": true
        }]"#,
        false,
    );
    app.apply_snapshot(snap_acked, true);
    let acked_folded = render_to_string(&mut app, 150, 36);
    assert!(
        acked_folded.contains("已确认 1 条"),
        "acked shift should fold into 已确认 1 条:\n{acked_folded}"
    );
    assert!(
        !acked_folded.contains("3.04M→2.00M/1%"),
        "acked shift details should stay hidden while folded:\n{acked_folded}"
    );
    assert!(
        acked_folded.contains("e 展开已确认"),
        "footer should advertise expand key:\n{acked_folded}"
    );

    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    let acked_expanded = render_to_string(&mut app, 150, 36);
    assert!(
        acked_expanded.contains("3.04M→2.00M/1%"),
        "expanding acked fold should reveal shift details:\n{acked_expanded}"
    );
    assert!(
        acked_expanded.contains("e 收起已确认"),
        "footer should advertise collapse key when expanded:\n{acked_expanded}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));

    // 4. Subsequent >1.5x drift re-surfaces as unacked fact line (still out of alert bar).
    let snap_resurfaced = make_snap(
        r#"[{
            "account": "acct-alpha",
            "pool": "gemini",
            "poolLabel": "Gemini",
            "window": "weekly",
            "windowLabel": "周额度",
            "baselineRate": 3040000.0,
            "currentRate": 1000000.0,
            "ratio": 3.04,
            "acked": false
        }]"#,
        false,
    );
    app.apply_snapshot(snap_resurfaced, true);
    let resurfaced = render_to_string(&mut app, 150, 36);
    assert!(!resurfaced.contains("▲ 告警"), "resurfaced drift must still stay out of alert bar:\n{resurfaced}");
    assert!(
        resurfaced.contains("费率变化：acct-alpha Gemini 周额度 3.04M→1.00M/1%（近 24h 对比 7 天）"),
        "resurfaced drift should show standalone fact line again:\n{resurfaced}"
    );
    assert!(
        !resurfaced.contains("已确认 1 条"),
        "resurfaced drift must not stay folded:\n{resurfaced}"
    );
}

#[test]
fn w320_merged_work_default_expand_unregistered_filter_and_run_actions() {
    use delegate_tui::app::{AppAction, Overlay, ViewTab, WorkFilterMode, WorkRow};
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-30T03:30:00Z",
        "seq": 320,
        "repos": [{
            "path": "/home/dev/demo-api",
            "runsDir": "/home/dev/demo-api/.local/run/delegate",
            "runs": [
                {
                    "run": "20261130-020000-w100-scout",
                    "name": "探路鉴权边界",
                    "state": "answered",
                    "mode": "read-only",
                    "modelName": "flash",
                    "workId": "W100",
                    "startedAt": "2026-11-30T02:00:00Z",
                    "elapsedSeconds": 180,
                    "ageSeconds": 5400,
                    "tokens": {"total": 45000}
                },
                {
                    "run": "20261130-022000-w100-write",
                    "name": "实现令牌轮换",
                    "state": "running",
                    "mode": "write",
                    "modelName": "neon",
                    "workId": "W100",
                    "startedAt": "2026-11-30T02:20:00Z",
                    "elapsedSeconds": 600,
                    "ageSeconds": 600,
                    "tokens": {"total": 210000},
                    "review": {"status": "reviewing", "round": 2, "reworkRounds": 1},
                    "changes": {"files": 4, "added": 120, "deleted": 18}
                },
                {
                    "run": "20261130-010000-w101-r1",
                    "name": "修复缓存穿透",
                    "state": "delivered",
                    "mode": "write",
                    "modelName": "neon",
                    "workId": "W101",
                    "startedAt": "2026-11-30T01:00:00Z",
                    "elapsedSeconds": 240,
                    "ageSeconds": 7200,
                    "tokens": {"total": 80000}
                },
                {
                    "run": "20261130-013000-w101-r2",
                    "name": "reply to 修复缓存穿透",
                    "parent": "20261130-010000-w101-r1",
                    "chainName": "修复缓存穿透",
                    "chainRound": 2,
                    "state": "applied",
                    "mode": "write",
                    "modelName": "neon",
                    "workId": "W101",
                    "startedAt": "2026-11-30T01:30:00Z",
                    "elapsedSeconds": 300,
                    "ageSeconds": 3600,
                    "applied": true,
                    "tokens": {"total": 120000},
                    "changes": {"files": 2, "added": 40, "deleted": 5}
                },
                {
                    "run": "20261130-024500-ad-hoc-check",
                    "name": "临时基准检查",
                    "state": "delivered",
                    "mode": "write",
                    "modelName": "neon",
                    "startedAt": "2026-11-30T02:45:00Z",
                    "elapsedSeconds": 120,
                    "ageSeconds": 900,
                    "tokens": {"total": 32000},
                    "changes": {"files": 1, "added": 15, "deleted": 2}
                }
            ],
            "cleanedNotes": []
        }],
        "work": [
            {
                "id": "W100",
                "title": "令牌自动轮换",
                "repo": "/home/dev/demo-api",
                "repoLabel": "demo-api",
                "state": "active",
                "focus": "写手实现中",
                "runs": ["20261130-020000-w100-scout", "20261130-022000-w100-write"],
                "eta": {"compactBadge": "~03:45", "stoppedClock": false}
            },
            {
                "id": "W101",
                "title": "缓存穿透修复",
                "repo": "/home/dev/demo-api",
                "repoLabel": "demo-api",
                "state": "done",
                "focus": "已合入",
                "runs": ["20261130-013000-w101-r2"]
            },
            {
                "id": "R:ad-hoc-check",
                "ephemeral": true,
                "title": "临时基准检查",
                "repo": "/home/dev/demo-api",
                "repoLabel": "demo-api",
                "state": "active",
                "runs": ["20261130-024500-ad-hoc-check"]
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);

    // 1. Default tab is Overview ('1'); switch to Work ('2') (4 tabs total, no Runs tab).
    assert_eq!(app.tab, ViewTab::Overview);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);
    let initial = render_to_string(&mut app, 150, 32);
    assert_lines_fit_width(&initial, 150);
    assert!(initial.contains("2 工作(1)"), "count should exclude done & ephemeral:\n{initial}");
    assert!(initial.contains("1 总览") && initial.contains("3 额度") && initial.contains("4 事件"), "{initial}");
    assert!(!initial.contains("3 运行"), "Runs tab must be removed:\n{initial}");
    assert!(!initial.contains("R:ad-hoc-check"), "ephemeral work row must be hidden:\n{initial}");

    // 2. Running work item W100 is expanded by default, showing chronological scout -> write sub-rows
    //    and total tokens (45K + 210K = 255.0K) on the work row.
    assert!(initial.contains("▾ ● W100"), "running work item W100 should default-expand:\n{initial}");
    assert!(initial.contains("255.0K"), "work row should show summed tokens 255.0K:\n{initial}");
    let scout_pos = initial.find("探路鉴权边界").expect("scout sub-row visible");
    let write_pos = initial.find("实现令牌轮换").expect("write sub-row visible");
    assert!(scout_pos < write_pos, "sub-rows must be chronological (scout before write):\n{initial}");
    assert!(initial.contains("侦·已答复") && initial.contains("写·审查中"), "{initial}");
    assert!(initial.contains("45.0K") && initial.contains("210.0K"), "sub-row tokens missing:\n{initial}");
    // Start clock is formatted as HH:MM in local time (e.g. 02:00 UTC or 10:00 UTC+8)
    assert!(initial.contains(":00") && initial.contains(":20"), "start times missing:\n{initial}");
    assert!(!initial.contains("未合"), "redundant trailing 未合 column must be removed:\n{initial}");
    assert!(initial.contains("未登记 1 条"), "unregistered fold missing at bottom:\n{initial}");
    assert!(!initial.contains("临时基准检查"), "non-running unregistered fold should default-collapse:\n{initial}");

    // 3. Running-only filter (`u`): keeps W100, hides collapsed finished/unregistered-without-active folds.
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    assert_eq!(app.work_filter_mode, WorkFilterMode::RunningOnly);
    let running_only = render_to_string(&mut app, 150, 32);
    assert!(running_only.contains("W100") && running_only.contains("仅看在跑"), "{running_only}");
    assert!(!running_only.contains("未登记"), "non-running unregistered group hidden in RunningOnly:\n{running_only}");
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.work_filter_mode, WorkFilterMode::All);

    // 4. Collapsing W100 with `Left` hides its sub-rows; expanding with `Right` restores them.
    assert!(matches!(
        app.selected_work_row.and_then(|i| app.work_rows.get(i)),
        Some(WorkRow::Item { .. })
    ));
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let collapsed = render_to_string(&mut app, 150, 32);
    assert!(collapsed.contains("▸ ● W100"), "Left should collapse W100:\n{collapsed}");
    assert!(!collapsed.contains("├─ ◆ 探路鉴权边界") && !collapsed.contains("实现令牌轮换"), "sub-rows should hide when collapsed:\n{collapsed}");
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let reexpanded = render_to_string(&mut app, 150, 32);
    assert!(reexpanded.contains("▾ ● W100") && reexpanded.contains("探路鉴权边界"), "{reexpanded}");

    // 5. Step down to W100's running write sub-row and verify all original Runs actions work on RunSub.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)); // scout
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)); // write
    assert!(matches!(
        app.selected_work_row.and_then(|i| app.work_rows.get(i)),
        Some(WorkRow::RunSub { .. })
    ));
    assert_eq!(app.selected_run().map(|r| r.run.as_str()), Some("20261130-022000-w100-write"));

    // Right pane switches to Run detail when RunSub is selected.
    let sub_detail = render_to_string(&mut app, 150, 32);
    assert!(sub_detail.contains("20261130-022000-w100-write"), "detail pane should show selected RunSub:\n{sub_detail}");

    // Enter -> OpenFullResult
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::OpenFullResult
    );
    // d -> OpenDiffStat
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        AppAction::OpenDiffStat
    );
    // s -> stop CommandModal
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert!(matches!(app.overlay, Overlay::CommandModal { .. }));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    // a / c / p -> apply / clean / reply CommandModal
    for key in ['a', 'c', 'p'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::CommandModal { .. }), "key '{key}' should open CommandModal on RunSub");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    }
    // y -> CopyClipboard with delegate command
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::CopyClipboard(_)
    ));

    // Left on RunSub returns cursor to parent work item W100.
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert!(matches!(
        app.selected_work_row.and_then(|i| app.work_rows.get(i)),
        Some(WorkRow::Item { .. })
    ));

    // 6. Expand 「已完成」 -> W101 is collapsed by default; expand W101 with Enter -> shows chronological reply rounds & 已合.
    let done_fold_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::FoldToggle { kind: delegate_tui::app::WorkFoldKind::Done, .. }))
        .expect("Done fold present");
    app.selected_work_row = Some(done_fold_idx);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // expand Done fold
    let w101_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::Item { work_idx, .. } if app.snapshot.work[*work_idx].id == "W101"))
        .expect("W101 visible after expanding Done fold");
    app.selected_work_row = Some(w101_idx);
    let w101_collapsed = render_to_string(&mut app, 150, 32);
    assert!(w101_collapsed.contains("▸ ✓ W101"), "finished work item W101 must default-collapse:\n{w101_collapsed}");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // expand W101 runs
    let w101_expanded = render_to_string(&mut app, 150, 32);
    assert!(w101_expanded.contains("▾ ✓ W101"), "{w101_expanded}");
    assert!(w101_expanded.contains("#2") && !w101_expanded.contains("补强回退用例 #1"), "multi-round left list shows current round #2 only:\n{w101_expanded}");
    assert!(w101_expanded.contains("已合入"), "merged status missing on applied round:\n{w101_expanded}");

    // 7. Expand 「未登记」 fold at the bottom -> reveals ad-hoc unregistered run.
    let unreg_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::FoldToggle { kind: delegate_tui::app::WorkFoldKind::Unregistered, .. }))
        .expect("Unregistered fold present");
    app.selected_work_row = Some(unreg_idx);
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let unreg_expanded = render_to_string(&mut app, 150, 36);
    assert!(unreg_expanded.contains("临时基准检查"), "expanding Unregistered fold must show ad-hoc run:\n{unreg_expanded}");

    // 8. Detail-pane focus + Left returns focus to List WITHOUT jumping/collapsing left selection.
    use delegate_tui::app::FocusPane;
    assert!(app.jump_to_run_by_id("20261130-022000-w100-write"));
    let _ = render_to_string(&mut app, 150, 32); // populate last_terminal_width >= 110
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.focus, FocusPane::Detail);
    let sel_before = app.selected_work_row;
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.focus, FocusPane::List, "Left from Detail pane must return focus to List");
    assert_eq!(app.selected_work_row, sel_before, "Left from Detail pane must not mutate left selection");
    assert_eq!(app.selected_run().map(|r| r.run.as_str()), Some("20261130-022000-w100-write"));

    // 9. Manually collapsing W100 then filtering `/` for its child run must still auto-expand W100.
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)); // jump back to W100
    app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)); // manually collapse W100
    let collapsed_manual = render_to_string(&mut app, 150, 32);
    assert!(collapsed_manual.contains("▸ ● W100"), "{collapsed_manual}");
    app.filter = "探路鉴权边界".to_string();
    app.rebuild_work_rows(None);
    let filtered = render_to_string(&mut app, 150, 32);
    assert!(
        filtered.contains("▾ ● W100") && filtered.contains("└─ ◆ 探路鉴权边界"),
        "filter match must expand manually collapsed work item:\n{filtered}"
    );
}

#[test]
fn w320_rework_overview_4_tab_hints_active_pool_and_historical_applied_round() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-11-30T04:00:00Z",
        "seq": 321,
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "stalePending": 1,
            "runningRuns": 1,
            "queuedRuns": 0,
            "workActivePool": 1,
            "workDeferred": 1,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": true,
            "p0Alert": true
        },
        "repos": [{
            "path": "/home/dev/demo-api",
            "runs": [
                {
                    "run": "20261120-010000-stale-old",
                    "name": "陈旧待处理任务",
                    "state": "delivered",
                    "mode": "write",
                    "finishedAgoSeconds": 200000,
                    "ageSeconds": 200000,
                    "changes": {"files": 1}
                },
                {
                    "run": "20261130-010000-hist-r1",
                    "name": "历史已合轮次",
                    "state": "applied",
                    "applied": true,
                    "mode": "write",
                    "elapsedSeconds": 180,
                    "tokens": {"total": 40000}
                },
                {
                    "run": "20261130-035000-hist-r2",
                    "name": "reply to 历史已合轮次",
                    "parent": "20261130-010000-hist-r1",
                    "chainName": "历史已合轮次",
                    "chainRound": 2,
                    "state": "running",
                    "mode": "write",
                    "elapsedSeconds": 60,
                    "tokens": {"total": 90000},
                    "tokensDelta": {"total": 50000}
                }
            ]
        }],
        "work": [
            {
                "id": "W300",
                "title": "暂缓项",
                "repo": "/home/dev/demo-api",
                "repoLabel": "demo-api",
                "state": "deferred"
            },
            {
                "id": "R:hist-r2",
                "ephemeral": true,
                "title": "虚拟运行项",
                "repo": "/home/dev/demo-api",
                "repoLabel": "demo-api",
                "state": "active",
                "runs": ["20261130-035000-hist-r2"]
            }
        ],
        "dagQueue": [
            {"name": "queued-next", "status": "pending", "repo": "/home/dev/demo-api"}
        ],
        "agyAccounts": {
            "active": "alpha",
            "liveDrifted": false,
            "accounts": [{
                "id": "alpha",
                "active": true,
                "quota": {"fetchedAt": "2026-11-30T03:59:50Z", "ok": false, "identityMismatch": true, "ageSeconds": 10, "entries": []}
            }]
        },
        "events": [],
        "lane": {}
    }"#;

    let snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-api"), 5);

    // 1. Work tab ('2'): multi-round run shows current active round #2 with tokensDelta (50.0K),
    //    NOT session-cumulative 90.0K, and avoids cluttering left list with historical round #1.
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let work_screen = render_to_string(&mut app, 150, 30);
    assert!(work_screen.contains("#2") && work_screen.contains("50.0K"), "reply round should display tokensDelta 50.0K:\n{work_screen}");
    assert!(!work_screen.contains("90.0K"), "reply round must not display cumulative 90.0K:\n{work_screen}");

    // 2. Overview tab ('1'): all hints point to 4-tab layout (按 2 / 按 3), zero old 按 1 查看/按 4/按 3 查看,
    //    and WorkChains header counts wc.active_pool() == 0 (excluding ephemeral R:hist-r2) and shows 空闲 (no contradictory 剩余).
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_wide = render_to_string(&mut app, 180, 44);
    assert_lines_fit_width(&ov_wide, 180);
    assert!(ov_wide.contains("推进 0 项 · 空闲"), "overview WorkChains must exclude ephemeral items & show 空闲 when 0:\n{ov_wide}");
    assert!(ov_wide.contains("按 2 查看工作表"), "empty work chain hint should point to tab 2:\n{ov_wide}");
    assert!(ov_wide.contains("按 2 详"), "deferred footnote hint should point to tab 2:\n{ov_wide}");
    assert!(ov_wide.contains("按 2 查看续派队列"), "dagQueue hint should point to tab 2:\n{ov_wide}");
    assert!(ov_wide.contains("按 2 查看"), "stale pending fold hint should point to tab 2:\n{ov_wide}");
    assert!(ov_wide.contains("按 3 核对"), "quota identityMismatch hint should point to tab 3:\n{ov_wide}");
    assert!(ov_wide.contains("按 3 详"), "7d trend hint should point to tab 3:\n{ov_wide}");
    assert!(!ov_wide.contains("按 1 查看工作表") && !ov_wide.contains("按 4 核对") && !ov_wide.contains("按 4 详") && !ov_wide.contains("按 3 查看"), "stale hint leaked in wide overview:\n{ov_wide}");

    let ov_narrow = render_to_string(&mut app, 96, 56);
    assert_lines_fit_width(&ov_narrow, 96);
    assert!(ov_narrow.contains("推进 0 ·"), "narrow overview WorkChains must exclude ephemeral items:\n{ov_narrow}");
    assert!(ov_narrow.contains("按 2 展开"), "narrow stale fold hint should point to tab 2:\n{ov_narrow}");
    assert!(ov_narrow.contains("按 2 查看工作表"), "narrow empty work chain hint should point to tab 2:\n{ov_narrow}");
    assert!(!ov_narrow.contains("按 1 查看工作表") && !ov_narrow.contains("按 3 展开"), "stale hint leaked in narrow overview:\n{ov_narrow}");
}

#[test]
fn colab_capsule_detail_card_confirm_modal_and_silent_hidden_p7() {
    use delegate_tui::app::{AppAction, ViewTab};
    use delegate_tui::colab::{ColabIdleAlert, ColabIdleReason, ColabSession, ColabState};

    let mut app = make_sample_app();
    assert!(app.colab.is_none());

    // 1. P7: when colab is None (uninstalled/unauthorized), zero Colab chrome across all views,
    //    and `X` is a silent no-op.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
        AppAction::None
    );
    assert!(matches!(app.overlay, Overlay::None));
    let work_hidden = render_to_string(&mut app, 160, 32);
    assert!(
        !work_hidden.contains("Colab"),
        "P7 violation on Work tab:\n{work_hidden}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let ov_hidden = render_to_string(&mut app, 160, 36);
    assert!(
        !ov_hidden.contains("Colab"),
        "P7 violation on Overview tab:\n{ov_hidden}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let q_hidden = render_to_string(&mut app, 160, 36);
    assert!(
        !q_hidden.contains("Colab"),
        "P7 violation on Quota tab:\n{q_hidden}"
    );

    // 2. Idle state (`activeAssignments == 0`): minimalist gray capsule + detail card, `X` inactive.
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249976),
        rate_per_hr_x100: 0,
        active_assignments: 0,
        updated_at_epoch: Some(current_utc_epoch()),
        ..ColabState::default()
    });
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
        AppAction::None
    );
    let q_idle = render_to_string(&mut app, 160, 36);
    assert_lines_fit_width(&q_idle, 160);
    assert!(
        q_idle.contains("Colab 2499.8 CU · 空闲"),
        "top bar idle capsule missing:\n{q_idle}"
    );
    assert!(
        q_idle.contains("Colab 算力 · 空闲") && q_idle.contains("余额 2499.76 CU"),
        "quota Colab detail card missing:\n{q_idle}"
    );

    // 3. Running healthy state: highlighted top bar capsule + Overview/Quota session telemetry.
    let now = current_utc_epoch();
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249810),
        rate_per_hr_x100: 180,
        active_assignments: 1,
        sessions: vec![ColabSession {
            name: "train-l4".to_string(),
            gpu: "L4".to_string(),
            started_at: Some("2026-11-30T05:00:00Z".to_string()),
            local_pid: Some(42424),
            run_name: Some("exp-v3".to_string()),
            step: Some(12400),
            last_log_at: Some("2026-11-30T06:00:00Z".to_string()),
            last_ckpt_at: Some("2026-11-30T05:45:00Z".to_string()),
            log_path: Some("/tmp/exp-v3.log".to_string()),
            status: "running".to_string(),
            from_status_file: true,
            ..ColabSession::default()
        }],
        updated_at_epoch: Some(now),
        ..ColabState::default()
    });
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_running = render_to_string(&mut app, 180, 42);
    assert_lines_fit_width(&ov_running, 180);
    assert!(
        ov_running.contains("Colab ⚡ L4 · 1.8 CU/h · 剩 2498.1 CU · exp-v3 step 12400"),
        "running capsule missing:\n{ov_running}"
    );
    assert!(
        ov_running.contains("Colab 算力 · 运行中")
            && ov_running.contains("[train-l4] L4")
            && ov_running.contains("已跑")
            && ov_running.contains("日志")
            && ov_running.contains("ckpt"),
        "overview Colab detail card telemetry missing:\n{ov_running}"
    );
    assert!(
        ov_running.contains("X 停Colab"),
        "bottom bar should hint X 停Colab when active:\n{ov_running}"
    );

    // 4. Idle alert state: red alarm capsule prioritized on wide & narrow screens + detail warning.
    if let Some(ref mut c) = app.colab {
        c.idle_alert = Some(ColabIdleAlert {
            gpu: "L4".to_string(),
            idle_mins: 8,
            reason: ColabIdleReason::DeadPid {
                session_name: "train-l4".to_string(),
                pid: 42424,
            },
        });
    }
    let ov_alarm = render_to_string(&mut app, 140, 40);
    assert_lines_fit_width(&ov_alarm, 140);
    assert!(
        ov_alarm.contains("Colab ⚠ L4 空转 8m (1.8 CU/h) · 按 X 停机"),
        "idle alarm capsule missing:\n{ov_alarm}"
    );
    assert!(
        ov_alarm.contains("PID 42424") && ov_alarm.contains("空转告警"),
        "idle alarm detail missing:\n{ov_alarm}"
    );

    // Narrow 80-col screen must still surface the idle alarm without overflowing.
    let narrow_alarm = render_to_string(&mut app, 80, 32);
    assert_lines_fit_width(&narrow_alarm, 80);
    assert!(
        narrow_alarm.contains("Colab ⚠ L4 空转 8m"),
        "narrow screen dropped idle alarm:\n{narrow_alarm}"
    );

    // 5. `X` opens explicit secondary confirmation modal, `n` cancels, `X` + `y` emits StopColab.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
        AppAction::Redraw
    );
    assert!(matches!(app.overlay, Overlay::ConfirmColabStop { .. }));
    let modal_screen = render_to_string(&mut app, 120, 32);
    assert_lines_fit_width(&modal_screen, 120);
    assert!(
        modal_screen.contains("确认停止 Colab 运行时")
            && modal_screen.contains("colab stop -s train-l4")
            && modal_screen.contains("Enter/y 确认停机"),
        "stop confirm modal missing expected text:\n{modal_screen}"
    );

    // Cancel with `n`.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
        AppAction::Redraw
    );
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.colab_stopping);

    // Confirm with `X` then `y`.
    app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::StopColab(Some("train-l4".to_string()))
    );
    assert!(matches!(app.overlay, Overlay::None));
    assert!(app.colab_stopping);

    // 6. `R` triggers RefreshColab on Overview/Quota/Events, while Work tab preserves `R` for Reply.
    app.tab = ViewTab::Overview;
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE)),
        AppAction::RefreshColab
    );
    app.tab = ViewTab::Quota;
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE)),
        AppAction::RefreshColab
    );
    app.tab = ViewTab::Events;
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE)),
        AppAction::RefreshColab
    );
    app.tab = ViewTab::Work;
    let work_r = app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
    assert_ne!(
        work_r,
        AppAction::RefreshColab,
        "Work tab must preserve R for WriteAction::Reply"
    );
}

#[test]
fn colab_multi_session_stop_modal_targets_alerting_session_and_top_bar_fits_medium_widths() {
    use delegate_tui::app::AppAction;
    use delegate_tui::colab::{ColabIdleAlert, ColabIdleReason, ColabSession, ColabState};

    let mut app = make_sample_app();
    app.tab = delegate_tui::app::ViewTab::Work;
    let now = current_utc_epoch();

    // 1. Multi-session: sessions[0] is healthy (`train-a` L4), sessions[1] is alerting (`train-b` A100).
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249050),
        rate_per_hr_x100: 360,
        active_assignments: 2,
        sessions: vec![
            ColabSession {
                name: "train-a".to_string(),
                gpu: "L4".to_string(),
                local_pid: Some(1001),
                run_name: Some("exp-healthy".to_string()),
                step: Some(100),
                status: "running".to_string(),
                from_status_file: true,
                ..ColabSession::default()
            },
            ColabSession {
                name: "train-b".to_string(),
                gpu: "A100".to_string(),
                local_pid: Some(2002),
                run_name: Some("exp-stuck".to_string()),
                step: Some(500),
                status: "running".to_string(),
                from_status_file: true,
                ..ColabSession::default()
            },
        ],
        updated_at_epoch: Some(now),
        idle_alert: Some(ColabIdleAlert {
            gpu: "A100".to_string(),
            idle_mins: 9,
            reason: ColabIdleReason::DeadPid {
                session_name: "train-b".to_string(),
                pid: 2002,
            },
        }),
        ..ColabState::default()
    });

    // Pressing `X` must target `train-b` (A100, exp-stuck step 500), NOT healthy `train-a`.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)),
        AppAction::Redraw
    );
    let modal = render_to_string(&mut app, 120, 30);
    assert_lines_fit_width(&modal, 120);
    assert!(
        modal.contains("colab stop -s train-b")
            && modal.contains("A100")
            && modal.contains("exp-stuck step 500"),
        "confirm modal must target alerting session train-b:\n{modal}"
    );
    assert!(
        !modal.contains("colab stop -s train-a") && !modal.contains("exp-healthy"),
        "confirm modal must not show healthy session train-a:\n{modal}"
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::StopColab(Some("train-b".to_string()))
    );
    app.colab_stopping = false;

    // 2. Top-bar IdleAlert at 110 cols AND 80 cols with active `/` filter must NOT disappear.
    app.filter = "abcdefgh".to_string();
    let s110 = render_to_string(&mut app, 110, 28);
    assert_lines_fit_width(&s110, 110);
    let top110 = s110.lines().next().unwrap_or("");
    assert!(
        top110.contains("Colab ⚠ A100") && top110.contains("滤:abcdefgh"),
        "110-col filtered top bar must keep both idle alarm and filter badge:\n{top110}"
    );

    let s80 = render_to_string(&mut app, 80, 28);
    assert_lines_fit_width(&s80, 80);
    let top80 = s80.lines().next().unwrap_or("");
    assert!(
        top80.contains("Colab ⚠") && top80.contains("滤:"),
        "80-col filtered top bar must keep both idle alarm and filter badge:\n{top80}"
    );

    // 3. Top-bar Running capsule with long runName at 120 cols and 140 cols must fit (never break/drop).
    app.filter.clear();
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249810),
        rate_per_hr_x100: 180,
        active_assignments: 1,
        sessions: vec![ColabSession {
            name: "train-l4".to_string(),
            gpu: "L4".to_string(),
            run_name: Some("very-long-experiment-run-name-2026".to_string()),
            step: Some(12400),
            status: "running".to_string(),
            from_status_file: true,
            ..ColabSession::default()
        }],
        updated_at_epoch: Some(now),
        ..ColabState::default()
    });

    let s120 = render_to_string(&mut app, 120, 28);
    assert_lines_fit_width(&s120, 120);
    let top120 = s120.lines().next().unwrap_or("");
    assert!(
        top120.contains("Colab ⚡ L4"),
        "120-col top bar must retain fitted Running capsule:\n{top120}"
    );

    let s140 = render_to_string(&mut app, 140, 28);
    assert_lines_fit_width(&s140, 140);
    let top140 = s140.lines().next().unwrap_or("");
    assert!(
        top140.contains("Colab ⚡ L4 · 1.8 CU/h · 剩 2498.1 CU") && top140.contains("step 12400"),
        "140-col top bar must preserve balance and step while truncating long runName:\n{top140}"
    );
}

#[test]
fn colab_idle_capsule_fits_110_115_120_and_160_cols_with_account_and_merged_today() {
    use delegate_tui::colab::ColabState;

    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedEpoch": 1796052900,
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "runningRuns": 3,
            "queuedRuns": 0,
            "mergedToday": 41,
            "p0Alert": false,
            "quotaAlert": false,
            "pendingHasUrgent": false
        },
        "repos": [{
            "path": "/home/dev/demo-api",
            "runs": [
                {"run": "20261130-150000-r1", "name": "run-1", "state": "running", "mode": "write", "ageSeconds": 60}
            ]
        }],
        "work": [],
        "agyAccounts": {
            "active": "dan@example.com",
            "accounts": [{
                "id": "dan@example.com",
                "active": true,
                "quota": {
                    "ok": true,
                    "fetchedAt": "2026-11-30T15:30:00Z",
                    "entries": [
                        {"pool": "Gemini Pro", "window": "weekly", "remainingPct": 73.0}
                    ]
                }
            }]
        },
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/demo-api")),
    )
    .expect("snapshot parses");
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/demo-api"),
        5,
    );
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249976),
        rate_per_hr_x100: 0,
        active_assignments: 0,
        updated_at_epoch: Some(current_utc_epoch()),
        ..ColabState::default()
    });

    // 160 cols: full idle capsule + 今日合入 41 both visible
    let s160 = render_to_string(&mut app, 160, 28);
    assert_lines_fit_width(&s160, 160);
    let top160 = s160.lines().next().unwrap_or("");
    assert!(
        top160.contains("Colab 2499.8 CU · 空闲") && top160.contains("今日合入 41"),
        "160-col top bar must keep full Colab idle capsule and merged count:\n{top160}"
    );

    // 120 cols: compact Colab 2.5k capsule visible (prioritized above 今日合入)
    let s120 = render_to_string(&mut app, 120, 28);
    assert_lines_fit_width(&s120, 120);
    let top120 = s120.lines().next().unwrap_or("");
    assert!(
        top120.contains("Colab 2.5k") && top120.contains("周73%"),
        "120-col top bar must show compact Colab 2.5k alongside account summary:\n{top120}"
    );

    // 115 cols: compact Colab 2.5k + account summary both visible
    let s115 = render_to_string(&mut app, 115, 28);
    assert_lines_fit_width(&s115, 115);
    let top115 = s115.lines().next().unwrap_or("");
    assert!(
        top115.contains("Colab 2.5k") && top115.contains("周73%"),
        "115-col top bar must show compact Colab 2.5k and account summary:\n{top115}"
    );

    // 110 cols: Colab capsule still guaranteed visible without overflow (compact or full)
    let s110 = render_to_string(&mut app, 110, 28);
    assert_lines_fit_width(&s110, 110);
    let top110 = s110.lines().next().unwrap_or("");
    assert!(
        top110.contains("Colab 2.5k") || top110.contains("Colab 2499.8 CU"),
        "110-col top bar must retain Colab capsule:\n{top110}"
    );

    // 80 cols: ultra-compact fits without overflow (full or compact, and degrades under filter)
    let s80 = render_to_string(&mut app, 80, 28);
    assert_lines_fit_width(&s80, 80);
    let top80 = s80.lines().next().unwrap_or("");
    assert!(
        top80.contains("Colab 2.5k") || top80.contains("Colab 2499.8 CU"),
        "80-col ultra-compact top bar should fit Colab capsule:\n{top80}"
    );
    app.filter = "abcdefgh".to_string();
    let s80_filtered = render_to_string(&mut app, 80, 28);
    assert_lines_fit_width(&s80_filtered, 80);
    let top80_f = s80_filtered.lines().next().unwrap_or("");
    assert!(
        top80_f.contains("Colab 2.5k") && top80_f.contains("滤:abcdefgh"),
        "80-col filtered ultra-compact top bar should degrade to compact Colab 2.5k:\n{top80_f}"
    );
}

#[test]
fn unregistered_runs_prioritize_active_and_fold_converged_history_with_space_and_jump() {
    use delegate_tui::app::{WorkFoldKind, WorkRow};

    let mut runs_json = Vec::new();
    // 12 early-morning converged runs (applied / adopted scout / collected / superseded parent)
    for i in 0..8 {
        runs_json.push(format!(
            r#"{{"run":"20261130-080{i}00-hist-merged-{i}","name":"早上已合任务{i}","state":"delivered","mode":"write","applied":true,"startedAt":"2026-11-30T08:0{i}:00Z","elapsedSeconds":120}}"#
        ));
    }
    runs_json.push(
        r#"{"run":"20261130-090000-hist-scout","name":"早上探路已采图","state":"answered","mode":"read-only","scoutAdoptedBy":"20261130-091000-writer","startedAt":"2026-11-30T09:00:00Z","elapsedSeconds":60}"#.to_string(),
    );
    runs_json.push(
        r#"{"run":"20261130-092000-hist-read","name":"早上只读已收取","state":"answered","mode":"read-only","resultReadAt":"2026-11-30T09:25:00Z","startedAt":"2026-11-30T09:20:00Z","elapsedSeconds":40}"#.to_string(),
    );
    runs_json.push(
        r#"{"run":"20261130-093000-hist-cleaned","name":"早上已清理任务","state":"cleaned","mode":"write","cleaned":true,"startedAt":"2026-11-30T09:30:00Z"}"#.to_string(),
    );
    runs_json.push(
        r#"{"run":"20261130-121915-line-b-b0-reproject","name":"line-b-b0-reproject","state":"delivered","mode":"write","applied":false,"repliedAt":"2026-11-30T12:48:56Z","repliedBy":"20261130-124856-0bac","finishedAt":"2026-11-30T12:19:00Z","startedAt":"2026-11-30T12:00:00Z","changes":{"files":2,"added":20,"deleted":4}}"#.to_string(),
    );
    // 1 pending run + 2 later running runs
    runs_json.push(
        r#"{"run":"20261130-140000-pending-fix","name":"待合入修复","state":"delivered","mode":"write","applied":false,"startedAt":"2026-11-30T14:00:00Z","finishedAt":"2026-11-30T14:20:00Z","changes":{"files":1,"added":10,"deleted":2}}"#.to_string(),
    );
    runs_json.push(
        r#"{"run":"20261130-150000-running-a","name":"正在跑任务A","state":"running","mode":"write","startedAt":"2026-11-30T15:00:00Z","ageSeconds":300,"elapsedSeconds":300}"#.to_string(),
    );
    runs_json.push(
        r#"{"run":"20261130-151000-running-b","name":"正在跑任务B","state":"running","mode":"write","startedAt":"2026-11-30T15:10:00Z","ageSeconds":120,"elapsedSeconds":120}"#.to_string(),
    );

    let snap_raw = format!(
        r#"{{"schemaVersion":1,"generatedEpoch":1796052900,"repos":[{{"path":"/home/dev/app","runs":[{}]}}],"work":[],"events":[],"lane":{{}},"dagQueue":[],"merges":[],"candidates":[]}}"#,
        runs_json.join(",")
    );
    let snap = delegate_tui::data::parse_snapshot_json(
        &snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/app")),
    )
    .expect("snapshot parses");
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/app"), 5);
    app.tab = delegate_tui::app::ViewTab::Work;

    // Work first screen (120x24): running runs at very top, pending below them, all 12 converged
    // historical runs collapsed under `▸ 历史已收敛 12 条（Space 展开）` (not crowding first screen).
    let screen = render_to_string(&mut app, 120, 24);
    assert_lines_fit_width(&screen, 120);
    let body = &screen[screen.find("未登记").expect("unregistered header")..];
    let pos_run_a = body.find("正在跑任务A").expect("running-a must be visible on first screen");
    let pos_run_b = body.find("正在跑任务B").expect("running-b must be visible on first screen");
    let pos_pend = body.find("待合入修复").expect("pending run must be visible on first screen");
    let pos_hist = body
        .find("▸ 历史已收敛 12 条（Space 展开）")
        .expect("history fold must be visible and collapsed by default");
    assert!(
        pos_run_a < pos_pend && pos_run_b < pos_pend && pos_pend < pos_hist,
        "running runs must be above pending and history fold:\n{screen}"
    );
    assert!(
        !screen.contains("早上已合任务0") && !screen.contains("line-b-b0-reproject"),
        "converged history runs must stay folded by default:\n{screen}"
    );
    // Superseded parent must not inflate 待主控 count (only `待合入修复` counts = 1).
    assert!(
        screen.contains("待主控 1"),
        "superseded parent must not count in 待主控:\n{screen}"
    );

    // Select `历史已收敛 12 条` and press Space -> expands and drops contradictory `Space 展开`.
    let hist_idx = app
        .work_rows
        .iter()
        .position(|r| {
            matches!(
                r,
                WorkRow::FoldToggle {
                    kind: WorkFoldKind::UnregisteredHistory,
                    count: 12,
                    expanded: false,
                }
            )
        })
        .expect("UnregisteredHistory fold row");
    app.selected_work_row = Some(hist_idx);
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let expanded_screen = render_to_string(&mut app, 120, 32);
    assert!(
        expanded_screen.contains("▾ 历史已收敛 12 条")
            && !expanded_screen.contains("▾ 历史已收敛 12 条（Space 展开）"),
        "expanded history fold must not keep Space 展开:\n{expanded_screen}"
    );
    assert!(
        expanded_screen.contains("早上已合任务0"),
        "expanding history fold should reveal converged runs:\n{expanded_screen}"
    );

    // Collapse back, then `jump_to_run_by_id` to superseded historical run -> auto-expands history
    // and renders `已续作` / `续作` (not `待合入` / `未合`).
    app.work_unregistered_history_expanded = false;
    app.rebuild_work_rows(None);
    assert!(app.jump_to_run_by_id("20261130-121915-line-b-b0-reproject"));
    assert!(app.work_unregistered_history_expanded);
    let jumped = render_to_string(&mut app, 130, 32);
    assert!(
        jumped.contains("line-b-b0-reproject") && jumped.contains("写·已续作") && jumped.contains("续作"),
        "superseded parent should render as 已续作/续作 after jumping:\n{jumped}"
    );
}

#[test]
fn deferred_and_candidates_fold_labels_drop_expand_hint_when_expanded() {
    use delegate_tui::app::{WorkFoldKind, WorkRow};

    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedEpoch": 1796052900,
        "eta": {
            "work": {
                "earliestDeferredClock": "17:42"
            }
        },
        "repos": [],
        "work": [
            {
                "id": "W042",
                "title": "暂缓任务A",
                "repo": "/home/dev/app",
                "repoLabel": "app",
                "state": "deferred",
                "deferReason": "等窗口",
                "deferUntil": "2026-11-30T17:42:00Z",
                "focus": "暂缓至 17:42",
                "next": "work show W042",
                "createdAt": "2026-11-30T08:00:00Z",
                "updatedAt": "2026-11-30T08:00:00Z",
                "stateSince": "2026-11-30T08:00:00Z"
            }
        ],
        "candidates": [
            {
                "id": "C001",
                "title": "候选重构项",
                "repo": "/home/dev/app",
                "repoLabel": "app",
                "sourceRun": "20261130-080000-scout",
                "summary": "候选说明"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": []
    }"#;
    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/app")),
    )
    .expect("snapshot parses");
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/app"), 5);
    app.tab = delegate_tui::app::ViewTab::Work;

    // 1. Collapsed `暂缓 1 条`: left shows `▸ 暂缓 1 条（最早 17:42 · Space 展开）`
    let def_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::FoldToggle { kind: WorkFoldKind::Deferred, .. }))
        .expect("Deferred fold row");
    app.selected_work_row = Some(def_idx);
    let collapsed = render_to_string(&mut app, 120, 24);
    assert!(
        collapsed.contains("▸ 暂缓 1 条（最早 17:42 · Space 展开）"),
        "collapsed deferred fold should show Space 展开:\n{collapsed}"
    );

    // 2. Press Space to expand -> left shows `▾ 暂缓 1 条（最早 17:42）`, right shows `Space 折叠`
    //    (or `折叠` when left pane < 70 cols), and the selected line must NOT contain `Space 展开`.
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let expanded_wide = render_to_string(&mut app, 150, 24);
    let def_line_wide = expanded_wide
        .lines()
        .find(|l| l.contains("▾ 暂缓 1 条"))
        .expect("expanded deferred line missing");
    assert!(
        def_line_wide.contains("▾ 暂缓 1 条（最早 17:42）")
            && def_line_wide.contains("Space 折叠")
            && !def_line_wide.contains("Space 展开"),
        "expanded deferred fold line must not contradict right-side Space 折叠:\n{def_line_wide}"
    );
    let expanded_120 = render_to_string(&mut app, 120, 24);
    let def_line_120 = expanded_120
        .lines()
        .find(|l| l.contains("▾ 暂缓 1 条"))
        .expect("expanded deferred 120-col line missing");
    assert!(
        def_line_120.contains("▾ 暂缓 1 条（最早 17:42）")
            && def_line_120.contains("折叠")
            && !def_line_120.contains("Space 展开"),
        "120-col expanded deferred fold line must not contain Space 展开:\n{def_line_120}"
    );

    // 3. Same check for `侦察候选 1 条`
    let cand_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::FoldToggle { kind: WorkFoldKind::Candidates, .. }))
        .expect("Candidates fold row");
    app.selected_work_row = Some(cand_idx);
    let cand_collapsed = render_to_string(&mut app, 150, 24);
    assert!(
        cand_collapsed.contains("▸ 侦察候选 1 条（Space 展开 · p 挑草稿）"),
        "collapsed candidates fold should show Space 展开:\n{cand_collapsed}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let cand_expanded = render_to_string(&mut app, 150, 24);
    let cand_line = cand_expanded
        .lines()
        .find(|l| l.contains("▾ 侦察候选 1 条"))
        .expect("expanded candidates line missing");
    assert!(
        cand_line.contains("▾ 侦察候选 1 条（p 挑草稿）")
            && cand_line.contains("Space 折叠")
            && !cand_line.contains("Space 展开"),
        "expanded candidates fold line must not contradict right-side Space 折叠:\n{cand_line}"
    );
}

#[test]
fn seven_second_opinion_fixes_semantics_alignment_alerts_folds_and_dates() {
    use delegate_tui::app::{ViewTab, WorkFoldKind, WorkRow};
    use delegate_tui::model::format_run_start_clock;
    use delegate_tui::width::display_width;

    // 7a. Unit-level check on 5-col start clock: same-day HH:MM vs cross-day MM-DD.
    assert_eq!(
        format_run_start_clock(None, "20261130-091500-today", "2026-11-30", true),
        "09:15"
    );
    assert_eq!(
        format_run_start_clock(None, "20261127-021600-older", "2026-11-30", true),
        "11-27"
    );

    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedEpoch": 1796052900,
        "eta": {
            "work": {
                "earliestDeferredClock": "12-01 09:00"
            }
        },
        "alerts": [
            {
                "level": "P1",
                "kind": "controller_stalled",
                "label": "卡主控 3h16m",
                "message": "line-b-b0-reproject 待主控处理 → 按 1",
                "targetTab": 1,
                "targetId": "20261130-100000-line-b-b0-reproject"
            }
        ],
        "repos": [{
            "path": "/home/dev/app",
            "runs": [
                {
                    "run": "20261130-100000-line-b-b0-reproject",
                    "name": "line-b-b0-reproject",
                    "state": "delivered",
                    "mode": "write",
                    "applied": false,
                    "ageSeconds": 11760,
                    "elapsedSeconds": 240,
                    "tokens": {"total": 29500000},
                    "promptProtectedPaths": ["AGENTS.md"]
                },
                {
                    "run": "20261127-021600-stopped-applied",
                    "name": "agy新会话自动选号",
                    "state": "stopped",
                    "mode": "write",
                    "applied": true,
                    "ageSeconds": 306000,
                    "promptProtectedPaths": ["AGENTS.md"]
                },
                {
                    "run": "20261129-190400-t11-r1",
                    "name": "阶段 2 · T1.1",
                    "state": "delivered",
                    "mode": "write",
                    "question": true,
                    "applied": true,
                    "elapsedSeconds": 240,
                    "tokens": {"total": 900000}
                },
                {
                    "run": "20261129-191000-t11-r2",
                    "name": "reply to 阶段 2 · T1.1",
                    "parent": "20261129-190400-t11-r1",
                    "chainName": "阶段 2 · T1.1",
                    "state": "delivered",
                    "mode": "write",
                    "applied": true,
                    "chainRound": 2,
                    "elapsedSeconds": 180,
                    "tokens": {"total": 1800000},
                    "authorRounds": [
                        {
                            "round": 1,
                            "run": "20261129-190400-t11-r1",
                            "kind": "initial",
                            "path": "/home/dev/app/.local/run/delegate/20261129-190400-t11-r1/result.md",
                            "totalLines": 20,
                            "totalChars": 600,
                            "current": false
                        },
                        {
                            "round": 2,
                            "run": "20261129-191000-t11-r2",
                            "kind": "reply",
                            "path": "/home/dev/app/.local/run/delegate/20261129-191000-t11-r2/result.md",
                            "totalLines": 35,
                            "totalChars": 1200,
                            "current": true
                        }
                    ]
                },
                {
                    "run": "20261130-004700-collected-write",
                    "name": "rpi-aia-v032-smoke",
                    "state": "answered",
                    "mode": "write",
                    "applied": false,
                    "resultReadAt": "2026-11-30T01:00:00Z",
                    "elapsedSeconds": 840,
                    "tokens": {"total": 4000000}
                }
            ]
        }],
        "work": [
            {
                "id": "W318",
                "title": "跨天暂缓验证任务",
                "repo": "/home/dev/app",
                "repoLabel": "app",
                "state": "deferred",
                "deferReason": "等早间窗口",
                "deferUntil": "2026-12-01T09:00:00Z",
                "focus": "暂缓至 12-01 09:00",
                "next": "work show W318",
                "createdAt": "2026-11-30T01:00:00Z",
                "updatedAt": "2026-11-30T01:00:00Z",
                "stateSince": "2026-11-30T01:00:00Z"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": []
    }"#;

    let mut snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/app")),
    )
    .expect("snapshot parses");
    snap.today_ymd = "2026-11-30".to_string();

    // Fix 1b: stopped && applied badge is "已合入", not "已停止".
    let stopped_applied = snap
        .repos[0]
        .runs
        .iter()
        .find(|r| r.run == "20261127-021600-stopped-applied")
        .expect("stopped_applied run");
    assert_eq!(stopped_applied.state_badge(), "已合入");

    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/app"), 5);
    app.tab = ViewTab::Work;
    app.work_deferred_expanded = true;
    app.work_unregistered_expanded = Some(true);
    app.work_unregistered_history_expanded = true;
    app.rebuild_work_rows(None);

    // Put cursor on expanded Deferred fold toggle (Fix 5).
    let def_fold_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::FoldToggle { kind: WorkFoldKind::Deferred, .. }))
        .expect("Deferred fold row");
    app.selected_work_row = Some(def_fold_idx);

    let screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&screen, 120);

    // Multi-round left list shows current round #2 only (no duplicate historical #1 row) and never shows active `写·等决定`.
    assert!(
        screen.contains("阶段 2 · T1.1 #2") && !screen.contains("阶段 2 · T1.1 #1"),
        "left list should show current round #2 only without historical round #1:\n{screen}"
    );
    assert!(
        !screen.contains("写·等决定"),
        "historical round must not show active 等决定:\n{screen}"
    );

    // Fix 1b & 1c: stopped+applied shows `写·已合入` and `-` duration (not `3d13h`), cross-day `11-27`, and hides `[保?]`.
    let stopped_line = screen
        .lines()
        .find(|l| l.contains("agy新会话自动选号"))
        .expect("stopped_applied line visible");
    assert!(
        stopped_line.contains("写·已合入"),
        "stopped+applied must show 写·已合入:\n{stopped_line}"
    );
    assert!(
        !stopped_line.contains("3d"),
        "terminal run missing elapsedSeconds must not fall back to ageSeconds:\n{stopped_line}"
    );
    assert!(
        stopped_line.contains("11-27"),
        "cross-day run must show MM-DD:\n{stopped_line}"
    );
    assert!(
        !stopped_line.contains("保?"),
        "applied run must hide pre-merge [保?]:\n{stopped_line}"
    );

    // Fix 7b: unapplied run keeps `[保?]`, and same-day run shows `HH:MM`.
    let unapplied_line = screen
        .lines()
        .find(|l| l.contains("line-b-b0-reproj") && l.contains("写·待合入"))
        .expect("unapplied line visible");
    assert!(
        unapplied_line.contains("保?") && unapplied_line.contains("10:00"),
        "unapplied same-day run should keep [保?] and HH:MM:\n{unapplied_line}"
    );

    // Fix 2: no redundant trailing `未合` column, and `用量` header aligns vertically with `29.5M`!
    assert!(
        !screen.contains("未合"),
        "redundant trailing 未合 must not appear on run sub-rows:\n{screen}"
    );
    let header_line = screen
        .lines()
        .find(|l| l.contains("ID") && l.contains("状态") && l.contains("用量"))
        .expect("work table header line visible");
    let header_left_pane = header_line.split('│').nth(1).expect("header left pane");
    let run_left_pane = unapplied_line.split('│').nth(1).expect("run left pane");
    let header_tok_end = header_left_pane
        .find("用量")
        .map(|b| display_width(&header_left_pane[..b]) + display_width("用量"))
        .expect("用量 in header");
    let run_tok_end = run_left_pane
        .find("29.5M")
        .map(|b| display_width(&run_left_pane[..b]) + display_width("29.5M"))
        .expect("29.5M in run row");
    assert_eq!(
        header_tok_end, run_tok_end,
        "run token column right edge must vertically align with header 用量:\nheader: {header_left_pane}\nrun:    {run_left_pane}"
    );

    // Fix 3: on tab 2 (`2 工作`), alert strip must NOT display dead `→ 按 2`; shows `按 2 定位`.
    let alert_line = screen
        .lines()
        .find(|l| l.contains("▲ 告警(1)"))
        .expect("alert strip visible");
    assert!(
        !alert_line.contains("→ 按 2") && alert_line.contains("按 2 定位"),
        "same-tab alert strip must replace dead `→ 按 2` with locate hint:\n{alert_line}"
    );
    // On Overview tab (`1 总览`), alert strip keeps `→ 按 2`.
    app.tab = ViewTab::Overview;
    let ov_screen = render_to_string(&mut app, 120, 38);
    let ov_alert = ov_screen
        .lines()
        .find(|l| l.contains("▲ 告警(1)"))
        .expect("overview alert strip visible");
    assert!(
        ov_alert.contains("→ 按 2"),
        "non-Work tab alert strip must keep `→ 按 2`:\n{ov_alert}"
    );
    app.tab = ViewTab::Work;

    // Fix 4: at 120 cols (status_w = 14), header has no ellipsis and deferred item shows full `12-01 09:00`.
    assert!(
        header_left_pane.contains("此刻在干什么") && !header_left_pane.contains("..."),
        "120-col header must not truncate with ellipsis:\n{header_left_pane}"
    );
    let deferred_line = screen
        .lines()
        .find(|l| l.contains("W318"))
        .expect("W318 deferred row visible");
    assert!(
        deferred_line.contains("至 12-01 09:00") && !deferred_line.contains("暂缓至 "),
        "deferred row must strip duplicate 暂缓至 prefix and show full wakeup time:\n{deferred_line}"
    );

    // Fix 5: right pane shows fold summary when cursor is on expanded Deferred fold toggle,
    // and never tells user to expand an already-expanded fold.
    assert!(
        screen.contains("分组摘要 · 暂缓")
            && screen.contains("已展开")
            && screen.contains("最早唤醒")
            && screen.contains("进入首项查看详情")
            && screen.contains("折叠此分组")
            && !screen.contains("展开折叠组"),
        "expanded fold detail pane must show summary and consistent hints:\n{screen}"
    );

    // Fix 3 interaction: pressing `2` while already on `2 工作` jumps directly to the alerting run!
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(
        app.selected_run().map(|r| r.run.as_str()),
        Some("20261130-100000-line-b-b0-reproject"),
        "pressing `2` on Work tab must jump to the active Work alert target"
    );

    // Fix 6: detail pane round list uses Chinese `续复` instead of English `reply`.
    assert!(app.jump_to_run_by_id("20261129-191000-t11-r2"));
    let r2_screen = render_to_string(&mut app, 130, 38);
    assert!(
        r2_screen.contains("阶段 2 · T1.1 #2") && !r2_screen.contains("(第2轮·reply)"),
        "multi-round sub-row should use compact #2 suffix:\n{r2_screen}"
    );
    assert!(
        r2_screen.contains("续复") && !r2_screen.contains("·reply"),
        "detail pane round list must use Chinese 续复:\n{r2_screen}"
    );
}

#[test]
fn dump_html_cli_and_all_tabs_render_self_contained_dark_html() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::dump_html::render_app_to_html;
    use std::process::Command;

    // 1. Library rendering across all 4 tabs
    let mut app = make_sample_app();
    for tab in [ViewTab::Work, ViewTab::Overview, ViewTab::Quota, ViewTab::Events] {
        app.tab = tab;
        let html = render_app_to_html(&mut app, 120, 38).expect("render_app_to_html succeeds");
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("<pre class=\"tui-screen\" data-cols=\"120\" data-rows=\"38\">"));
        assert!(html.contains("class=\"c2"));
        assert!(html.contains("background:#") || html.contains("background: #0d1117"));
    }

    // 2. Binary CLI end-to-end test (`--dump-html --tab --snapshot --out`) without a TTY
    let tmp = std::env::temp_dir().join(format!(
        "delegate-tui-dump-html-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let snap_path = tmp.join("snap.json");
    let out_path = tmp.join("out.html");
    std::fs::write(
        &snap_path,
        r#"{"schemaVersion":1,"repos":[],"work":[],"events":[],"lane":{},"dagQueue":[],"merges":[]}"#,
    )
    .expect("write snapshot fixture");

    let bin = env!("CARGO_BIN_EXE_delegate-tui");
    let output = Command::new(bin)
        .args([
            "--dump-html",
            "100x30",
            "--tab",
            "work",
            "--snapshot",
            snap_path.to_str().unwrap(),
            "--out",
            out_path.to_str().unwrap(),
        ])
        .output()
        .expect("run delegate-tui --dump-html");
    assert!(
        output.status.success(),
        "delegate-tui --dump-html failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let html = std::fs::read_to_string(&out_path).expect("read dumped html");
    assert!(html.contains("<pre class=\"tui-screen\" data-cols=\"100\" data-rows=\"30\">"));
    assert!(html.contains("delegate"));

    // Also test stdout mode (without --out)
    let out_stdout = Command::new(bin)
        .args([
            "--dump-html",
            "80x24",
            "--tab",
            "overview",
            "--snapshot",
            snap_path.to_str().unwrap(),
        ])
        .output()
        .expect("run delegate-tui --dump-html to stdout");
    assert!(
        out_stdout.status.success(),
        "stdout mode failed: {}",
        String::from_utf8_lossy(&out_stdout.stderr)
    );
    let stdout_html = String::from_utf8_lossy(&out_stdout.stdout);
    assert!(stdout_html.contains("<pre class=\"tui-screen\" data-cols=\"80\" data-rows=\"24\">"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn board_ux_owner_pinned_section_repo_lane_filter_and_stage_tags() {
    use delegate_tui::app::{FocusPane, Overlay, ViewTab};
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "todayYmd": "2026-11-30",
        "repos": [
            {
                "path": "/home/dev/demo-app",
                "label": "demo-app",
                "runs": [
                    {"run":"20261130-100001-scout","name":"scout-arch","state":"scouting","mode":"read-only","tier":"scout","model":"m","workId":"W1"},
                    {"run":"20261130-100002-code","name":"impl-kernel","state":"running","mode":"write","tier":"write","model":"m","workId":"W2"},
                    {"run":"20261130-100003-acc","name":"verify-gpu","state":"running","mode":"write","tier":"write","model":"m","activity":{"kind":"running_accept","label":"在跑验收"},"workId":"W3"},
                    {"run":"20261130-100004-rev","name":"review-net","state":"running","mode":"write","tier":"write","model":"m","review":{"status":"reviewing","round":1},"workId":"W4"},
                    {"run":"20261130-100005-rew","name":"fix-race","state":"running","mode":"write","tier":"write","model":"m","review":{"status":"reworking","round":1,"reworkRounds":1},"workId":"W5"},
                    {"run":"20261130-100006-deliv","name":"ready-land","state":"delivered","mode":"write","tier":"write","model":"m","changes":{"files":2,"added":15,"deleted":3},"workId":"W6","worktreeSource":"/home/dev/demo-skills"}
                ]
            },
            {
                "path": "/home/dev/demo-skills",
                "label": "demo-skills",
                "runs": []
            }
        ],
        "work": [
            {"id":"Q01","title":"决定发版策略","repo":"/home/dev/demo-skills","repoLabel":"demo-skills","state":"ready","owner":{"kind":"nod","ask":"是否本周切到 v2","recommendation":"先灰度 10%","ifUndecided":"暂不切流","cost":"零成本"},"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W1","title":"探路架构","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"active","runs":["20261130-100001-scout"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W2","title":"编写核函数","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"active","runs":["20261130-100002-code"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W3","title":"跑通验收","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"active","runs":["20261130-100003-acc"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W4","title":"网络层审查","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"active","runs":["20261130-100004-rev"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W5","title":"修竞态返工","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"active","runs":["20261130-100005-rew"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"},
            {"id":"W6","title":"合入前校验","repo":"/home/dev/demo-app","repoLabel":"demo-app","state":"attention","runs":["20261130-100006-deliv"],"createdAt":"2026-11-30T01:00:00Z","updatedAt":"2026-11-30T01:00:00Z"}
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": []
    }"#;

    let snap = parse_snapshot_json(raw, None, None).expect("parse board ux snapshot");
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    assert_eq!(app.tab, ViewTab::Overview);
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);

    // 1. Pinned Owner section (`◆ 待你拍板 1 条`) at top + all 6 stage tags visible
    let s140 = render_to_string(&mut app, 140, 42);
    assert_lines_fit_width(&s140, 140);
    assert!(s140.contains("◆ 待你拍板 1 条"), "pinned owner section missing:\n{s140}");
    assert!(s140.contains("泳道:全部(l)"), "lane hint missing in title bar:\n{s140}");
    for tag in ["[探路]", "[编码]", "[验收]", "[审查]", "[返工]", "[待合]"] {
        assert!(s140.contains(tag), "missing stage tag {tag}:\n{s140}");
    }

    // Pressing Enter on Q01 in wide screen focuses detail pane directly
    assert_eq!(app.selected_work_item().map(|w| w.id.as_str()), Some("Q01"));
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.focus, FocusPane::Detail);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.focus, FocusPane::List);

    // Pressing Enter on Q01 in narrow screen opens WorkCard overlay directly
    let _ = render_to_string(&mut app, 90, 30);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Overlay::WorkCard { ref work_id, .. } if work_id == "Q01"));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Selecting W3 shows `阶段:验收` in right-hand WorkCard header; selecting its RunSub shows `[验收]` in detail header
    assert!(app.jump_to_work_id("W3"));
    let s_w3 = render_to_string(&mut app, 140, 36);
    assert!(s_w3.contains("阶段:验收"), "work card header missing stage pill:\n{s_w3}");
    assert!(app.jump_to_run_by_id("20261130-100003-acc"));
    let s_r3 = render_to_string(&mut app, 140, 36);
    assert!(s_r3.contains("[验收]"), "run detail header missing stage pill:\n{s_r3}");

    // 2. Repo lane quick switch (`l` key): 全部 -> demo-app -> demo-skills -> 全部
    assert_eq!(
        app.available_work_repos(),
        vec!["demo-app".to_string(), "demo-skills".to_string()]
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope.as_deref(), Some("demo-app"));
    let s_app = render_to_string(&mut app, 120, 30);
    assert_lines_fit_width(&s_app, 120);
    assert!(s_app.contains("泳道:demo-app"), "{s_app}");
    // demo-app lane has 0 owner items -> `◆ 待你拍板` takes ZERO space and excludes Q01!
    let app_body = &s_app[s_app.find("泳道:demo-app").expect("demo-app header")..];
    assert!(
        !app_body.contains("待你拍板"),
        "0 owner items in lane must take zero space:\n{s_app}"
    );
    assert!(app_body.contains("W2") && !app_body.contains("Q01"), "{s_app}");

    // Switch to demo-skills lane: only Q01 visible
    app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope.as_deref(), Some("demo-skills"));
    let s_skills = render_to_string(&mut app, 120, 30);
    assert_lines_fit_width(&s_skills, 120);
    assert!(s_skills.contains("泳道:demo-skills"), "{s_skills}");
    assert!(
        s_skills.contains("Q01") && !s_skills.contains("W2"),
        "demo-skills lane leaked demo-app work:\n{s_skills}"
    );

    // Cross-repo jump_to_run_by_id: W6 belongs to demo-app while its run's worktreeSource is
    // demo-skills; jumping to that run while filtered to demo-skills must clear the lane filter
    // so parent work item W6 is not filtered out and the run is actually selected.
    assert!(app.jump_to_run_by_id("20261130-100006-deliv"));
    assert_eq!(app.repo_scope, None);
    assert_eq!(
        app.selected_run().map(|r| r.run.as_str()),
        Some("20261130-100006-deliv")
    );

    // Esc resets lane filter back to All
    app.set_repo_scope(Some("demo-skills".to_string()));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.repo_scope, None);
    let s_reset = render_to_string(&mut app, 120, 30);
    assert!(s_reset.contains("Q01") && s_reset.contains("W2"), "{s_reset}");
}

#[test]
fn gpu_and_colab_side_by_side_compute_card_and_wide_top_bar_capsule() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::colab::ColabState;
    use delegate_tui::gpu::{GpuDevice, GpuState};
    use std::process::Command;

    let mut app = make_work_sample_app(None);
    assert!(app.gpu.is_none());

    // 1. P7: when gpu is None, zero GPU chrome anywhere
    app.tab = ViewTab::Overview;
    let ov_no_gpu = render_to_string(&mut app, 140, 38);
    assert!(!ov_no_gpu.contains("GPU"), "P7 violation:\n{ov_no_gpu}");

    // 2. Attach both remote GPU (5090 on gpu-1) and Colab (idle 2499.8 CU)
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(249_980),
        rate_per_hr_x100: 0,
        active_assignments: 0,
        updated_at_epoch: Some(1_700_000_000),
        ..ColabState::default()
    });
    app.gpu = Some(GpuState {
        devices: vec![GpuDevice {
            host: "gpu-1".to_string(),
            name: "NVIDIA GeForce RTX 5090".to_string(),
            short_name: "5090".to_string(),
            util_pct: Some(42),
            mem_used_mib: Some(12288),
            mem_total_mib: Some(32607),
            power_w: Some(180),
        }],
        updated_at_epoch: Some(1_700_000_000),
        stale: false,
        last_error: None,
    });

    // Overview at 120x38: combined side-by-side compute card shows both GPU and Colab cleanly;
    // top bar (< 135 cols) keeps Colab and does NOT crowd it out with GPU capsule.
    let ov120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ov120, 120);
    let top120 = ov120.lines().next().unwrap_or("");
    assert!(
        top120.contains("Colab 2.5k") || top120.contains("Colab 2499.8"),
        "120-col top bar must preserve Colab:\n{top120}"
    );
    assert!(!top120.contains("GPU 5090"), "top bar < 135 cols must not insert GPU capsule:\n{top120}");
    assert!(
        ov120.contains("5090 · 42% · 12/32G · 180W"),
        "120-col overview missing full GPU telemetry:\n{ov120}"
    );
    assert!(
        ov120.contains("Colab"),
        "120-col overview missing side-by-side Colab:\n{ov120}"
    );

    // Overview at 160x45: wide top bar (>= 135 cols) shows BOTH Colab AND GPU capsule;
    // body renders two side-by-side bordered cards (`GPU 算力` + `Colab 算力`).
    let ov160 = render_to_string(&mut app, 160, 45);
    assert_lines_fit_width(&ov160, 160);
    let top160 = ov160.lines().next().unwrap_or("");
    assert!(
        top160.contains("Colab") && top160.contains("GPU 5090 42%"),
        "160-col top bar should show both Colab and GPU capsule:\n{top160}"
    );
    assert!(
        ov160.contains("GPU 算力") && ov160.contains("Colab 算力") && ov160.contains("5090 · 42% · 12/32G · 180W"),
        "160-col overview should render side-by-side GPU and Colab cards:\n{ov160}"
    );

    // Quota tab (`3 额度`) at 120x38: renders GPU + Colab side by side
    app.tab = ViewTab::Quota;
    let q120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&q120, 120);
    assert!(
        q120.contains("5090 · 42% · 12/32G · 180W") && q120.contains("Colab"),
        "120-col quota tab missing GPU + Colab compute cards:\n{q120}"
    );

    // Narrow Overview (< 110 cols) shows GPU section cleanly
    app.tab = ViewTab::Overview;
    let ov80 = render_to_string(&mut app, 80, 40);
    assert_lines_fit_width(&ov80, 80);
    assert!(
        ov80.contains("5090 · 42% · 12/32G · 180W"),
        "80-col narrow overview missing GPU metrics:\n{ov80}"
    );

    // End-to-end `--dump-html --snapshot` with `DELEGATE_GPU_STATUS_FILE`
    let tmp = std::env::temp_dir().join(format!(
        "delegate-tui-gpu-dump-test-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let snap_path = tmp.join("snap.json");
    let gpu_path = tmp.join("gpu-status.json");
    std::fs::write(
        &snap_path,
        r#"{"schemaVersion":1,"repos":[],"work":[],"events":[],"lane":{},"dagQueue":[],"merges":[]}"#,
    )
    .unwrap();
    std::fs::write(
        &gpu_path,
        r#"{"updatedAt":"2026-11-30T09:00:00Z","host":"gpu-1","gpus":[{"name":"NVIDIA GeForce RTX 5090","utilPct":42,"memUsedMiB":12288,"memTotalMiB":32607,"powerW":180}]}"#,
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_delegate-tui");
    let out = Command::new(bin)
        .env("DELEGATE_GPU_STATUS_FILE", &gpu_path)
        .args([
            "--dump-html",
            "120x38",
            "--tab",
            "overview",
            "--snapshot",
            snap_path.to_str().unwrap(),
        ])
        .output()
        .expect("run dump-html with DELEGATE_GPU_STATUS_FILE");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let html = String::from_utf8_lossy(&out.stdout);
    assert!(
        html.contains("5090")
            && html.contains("42%")
            && html.contains("12/32G")
            && html.contains("180W")
            && html.contains("gpu-1"),
        "dump-html should render GPU telemetry from DELEGATE_GPU_STATUS_FILE"
    );
    // Isolation: --snapshot without DELEGATE_GPU_STATUS_FILE does not render host GPU status
    let out_isolated = Command::new(bin)
        .env_remove("DELEGATE_GPU_STATUS_FILE")
        .args([
            "--dump-html",
            "120x38",
            "--tab",
            "overview",
            "--snapshot",
            snap_path.to_str().unwrap(),
        ])
        .output()
        .expect("run isolated dump-html");
    assert!(out_isolated.status.success());
    let iso_html = String::from_utf8_lossy(&out_isolated.stdout);
    assert!(
        !iso_html.contains("5090"),
        "isolated --snapshot dump-html must not leak host GPU status"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn overview_4_quadrant_cross_repo_zero_contradiction_quota_titles_and_events_hint() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "todayYmd": "2026-11-30",
        "repos": [{
            "path": "/home/dev/demo-app",
            "runs": [
                {
                    "run": "20261130-164703-distill",
                    "name": "line-b-stage2",
                    "state": "running",
                    "mode": "write",
                    "modelName": "neon",
                    "elapsedSeconds": 3400,
                    "worktreeSource": "/home/dev/demo-app/tools/demo-rl"
                },
                {
                    "run": "20261130-172243-tui-ux",
                    "name": "delegate-tui-board",
                    "state": "running",
                    "mode": "write",
                    "modelName": "neon",
                    "elapsedSeconds": 1080,
                    "worktreeSource": "/home/dev/demo-lib"
                },
                {
                    "run": "20261130-171849-web",
                    "name": "web-clear-screen",
                    "state": "running",
                    "mode": "write",
                    "modelName": "neon",
                    "elapsedSeconds": 1260,
                    "worktreeSource": "/home/dev/demo-app"
                }
            ]
        }],
        "work": [],
        "eta": {
            "work": {
                "writeChains": 1,
                "devWallRange": "<5m",
                "earliestFinishP50Clock": "18:00"
            }
        },
        "events": [
            {"seq": 1, "at": "2026-11-30T09:22:43Z", "run": "20261130-172243-tui-ux", "repo": "/home/dev/demo-app", "kind": "started", "payload": {"name": "delegate-tui-board"}}
        ],
        "agyAccounts": {
            "active": "alpha-primary",
            "accounts": [
                {
                    "id": "alpha-primary",
                    "email": "alpha-primary@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-11-30T10:00:00Z",
                        "ok": true,
                        "ageSeconds": 240,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 70.0, "resetInSeconds": 518400},
                            {"pool": "Gemini Models", "window": "fiveHour", "remainingPct": 93.0, "resetInSeconds": 12000}
                        ]
                    }
                },
                {
                    "id": "beta-backup",
                    "email": "beta@example.test",
                    "active": false,
                    "quota": {
                        "fetchedAt": "2026-11-30T10:00:00Z",
                        "ok": true,
                        "ageSeconds": 240,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 7.0, "resetInSeconds": 200000}
                        ]
                    }
                },
                {
                    "id": "gamma-backup",
                    "email": "gamma@example.test",
                    "active": false,
                    "quota": {
                        "fetchedAt": "2026-11-30T10:00:00Z",
                        "ok": true,
                        "ageSeconds": 240,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 21.0, "resetInSeconds": 200000}
                        ]
                    }
                }
            ]
        },
        "analytics": {
            "daily7d": [
                {"ymd": "2026-11-30", "date": "11-30", "mergedCount": 42, "medianMergeSecs": 1320, "totalChains": 50, "firstRoundPass": 39}
            ]
        },
        "lane": {},
        "dagQueue": [],
        "merges": []
    }"#;

    let snap = parse_snapshot_json(raw, None, None).expect("parse 4-quadrant snapshot");
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/demo-app"), 5);
    assert_eq!(app.tab, ViewTab::Overview);

    // 1. Overview 120x38:
    //    - `工作表推进链 (推进 0 项 · 空闲)` never contradicts itself with `剩余 <5m`
    //    - Cross-repo runs show real repo names (`demo-rl`, `demo-lib`, `demo-app`)
    //    - Backup accounts fold into compact `备用: bet 7% · gam 21%`
    let ov120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ov120, 120);
    assert!(ov120.contains("工作表推进链 (推进 0 项 · 空闲)"), "zero active items must show 空闲:\n{ov120}");
    assert!(!ov120.contains("推进 0 项 · 剩余"), "contradictory 推进 0 项 · 剩余 leaked:\n{ov120}");
    assert!(
        ov120.contains("demo-rl") && ov120.contains("demo-lib") && ov120.contains("demo-app"),
        "running card must display real target repo names from worktreeSource:\n{ov120}"
    );
    assert!(
        ov120.contains("其余: bet 7% · gam 21%"),
        "other accounts should fold into compact summary line on Overview:\n{ov120}"
    );

    // 2. Quota tab (`3 额度`) at 120x38: right-pane titles fit with zero ellipsis truncation
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    let q120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&q120, 120);
    let title_24h = q120.lines().find(|l| l.contains("24h 走势")).expect("24h title");
    assert!(!title_24h.contains("走势…") && !title_24h.contains("更新…"), "24h title truncated:\n{title_24h}");
    let title_7d = q120.lines().find(|l| l.contains("近 7 天交付效率")).expect("7d eff title");
    assert!(!title_7d.contains('…'), "7d efficiency title truncated at 120 cols:\n{title_7d}");

    // 3. Events tab (`4 事件`) at 120x38: jump hint points to `「2 工作」`
    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    let ev120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ev120, 120);
    assert!(ev120.contains("跳到「2 工作」"), "events jump hint must point to 2 工作:\n{ev120}");
}

#[test]
fn global_repo_scope_decouples_overview_work_events_and_keeps_resources_shared() {
    let raw = r#"{
        "version": 1,
        "generatedAt": "2026-11-30T10:00:00Z",
        "todayYmd": "2026-11-30",
        "repos": [
            {
                "path": "/home/dev/demo-app",
                "label": "demo-app",
                "runs": [
                    {
                        "run": "20261130-090001-app-run",
                        "name": "app-live-task",
                        "state": "running",
                        "mode": "write",
                        "tier": "write",
                        "model": "m",
                        "elapsedSeconds": 120,
                        "workId": "W1"
                    },
                    {
                        "run": "20261130-090002-app-unreg",
                        "name": "app-loose-run",
                        "state": "running",
                        "mode": "read-only",
                        "tier": "scout",
                        "model": "m",
                        "elapsedSeconds": 45
                    },
                    {
                        "run": "20261130-085000-app-pend",
                        "name": "app-pending-fix",
                        "state": "delivered",
                        "mode": "write",
                        "tier": "write",
                        "model": "m",
                        "ageSeconds": 180,
                        "changes": {"files": 2, "added": 20, "deleted": 5}
                    }
                ]
            },
            {
                "path": "/home/dev/pi-rust",
                "label": "pi-rust",
                "runs": [
                    {
                        "run": "20261130-091000-pi-run",
                        "name": "pi-kernel-opt",
                        "state": "running",
                        "mode": "write",
                        "tier": "write",
                        "model": "m",
                        "elapsedSeconds": 90,
                        "workId": "W2"
                    },
                    {
                        "run": "20261130-091100-pi-unreg",
                        "name": "pi-loose-scout",
                        "state": "queued",
                        "mode": "read-only",
                        "tier": "scout",
                        "model": "m",
                        "queuedSeconds": 30
                    }
                ]
            }
        ],
        "work": [
            {
                "id": "Q1",
                "title": "决定缓存方案",
                "repo": "/home/dev/demo-app",
                "repoLabel": "demo-app",
                "state": "ready",
                "owner": {"kind": "nod", "ask": "是否启用 LRU"},
                "createdAt": "2026-11-30T01:00:00Z",
                "updatedAt": "2026-11-30T01:00:00Z"
            },
            {
                "id": "W1",
                "title": "优化应用主循环",
                "repo": "/home/dev/demo-app",
                "repoLabel": "demo-app",
                "state": "active",
                "runs": ["20261130-090001-app-run"],
                "createdAt": "2026-11-30T01:00:00Z",
                "updatedAt": "2026-11-30T01:00:00Z"
            },
            {
                "id": "W2",
                "title": "重构内核调度器",
                "repo": "/home/dev/pi-rust",
                "repoLabel": "pi-rust",
                "state": "active",
                "runs": ["20261130-091000-pi-run"],
                "createdAt": "2026-11-30T01:00:00Z",
                "updatedAt": "2026-11-30T01:00:00Z"
            }
        ],
        "recentDeliveries": [
            {
                "run": "20261130-070000-app-land",
                "name": "app-today-ship",
                "repo": "demo-app",
                "sourceRoot": "/home/dev/demo-app",
                "appliedAt": "2026-11-30T07:00:00Z",
                "appliedEpoch": 1796022000,
                "changesFiles": 3,
                "added": 40,
                "deleted": 10,
                "elapsedSeconds": 300,
                "rounds": 1,
                "conclusion": "demo-app delivered"
            },
            {
                "run": "20261130-073000-pi-land",
                "name": "pi-today-ship",
                "repo": "pi-rust",
                "sourceRoot": "/home/dev/pi-rust",
                "appliedAt": "2026-11-30T07:30:00Z",
                "appliedEpoch": 1796023800,
                "changesFiles": 2,
                "added": 25,
                "deleted": 5,
                "elapsedSeconds": 240,
                "rounds": 1,
                "conclusion": "pi-rust delivered"
            }
        ],
        "events": [
            {"seq": 1, "at": "2026-11-30T09:00:00Z", "kind": "delivered", "repo": "demo-app", "run": "20261130-085000-app-pend", "payload": {}},
            {"seq": 2, "at": "2026-11-30T09:10:00Z", "kind": "lane_acquired", "repo": "pi-rust", "run": "20261130-091000-pi-run", "payload": {"label": "cargo test"}},
            {"seq": 3, "at": "2026-11-30T09:11:00Z", "kind": "started", "repo": "pi-rust", "run": "20261130-091000-pi-run", "payload": {}},
            {"seq": 4, "at": "2026-11-30T09:12:00Z", "kind": "account_switched", "repo": "", "run": "", "payload": {"to": "alpha"}}
        ],
        "eta": {
            "wave": {"earliestP50Clock": "18:10", "waveP50Clock": "18:25", "waveP75Clock": "18:40"},
            "work": {"writeChains": 2, "devWallRange": "20m", "earliestFinishP50Clock": "18:30"}
        },
        "agyAccounts": {
            "active": "alpha",
            "accounts": [
                {
                    "id": "alpha",
                    "email": "alpha@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-11-30T09:58:00Z",
                        "ok": true,
                        "ageSeconds": 120,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 68.0, "resetInSeconds": 300000}
                        ]
                    }
                }
            ]
        },
        "diskHealth": {
            "level": "warn",
            "primary": {"usedPct": 85.0, "availBytes": 21474836480}
        },
        "dagQueue": [
            {"id": "q-app", "repo": "demo-app", "name": "app-next", "status": "pending"},
            {"id": "q-pi", "repo": "pi-rust", "name": "pi-next", "status": "pending"}
        ],
        "merges": []
    }"#;

    let snap =
        delegate_tui::data::parse_snapshot_json(raw, None, None).expect("parse multi-repo snapshot");
    // cwd inside `pi-rust` so `cwd_repo_key()` == Some("pi-rust") and it is sorted first!
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/pi-rust/src"),
        5,
    );
    assert_eq!(app.cwd_repo_key().as_deref(), Some("pi-rust"));
    assert_eq!(
        app.available_work_repos(),
        vec!["pi-rust".to_string(), "demo-app".to_string()]
    );

    // 1. Unscoped (`全部`): top bar has muted `[全部]`, global pulse & global wave clock
    let p_all = app.scoped_pulse();
    assert_eq!(p_all.owner_open, 1);
    assert_eq!(p_all.controller_pending, 1);
    assert_eq!(p_all.running_runs, 3);
    assert_eq!(p_all.queued_runs, 1);
    assert_eq!(p_all.merged_today, 2);

    let ov_all_120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ov_all_120, 120);
    let top_all = ov_all_120.lines().next().expect("top bar");
    assert!(top_all.contains("[全部]"), "multi-repo top bar missing [全部]:\n{top_all}");
    assert!(top_all.contains("本波 18:25"), "unscoped top bar missing wave clock:\n{top_all}");
    assert!(ov_all_120.contains("是否启用 LRU") && ov_all_120.contains("重构内核调度器"), "{ov_all_120}");
    assert!(ov_all_120.contains("主盘 85%"), "disk health must show:\n{ov_all_120}");

    // Narrow (<92) unscoped omits `[全部]` to save width
    let ov_all_80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov_all_80, 80);
    let top_all_80 = ov_all_80.lines().next().expect("top bar 80");
    assert!(!top_all_80.contains("[全部]"), "narrow <92 should omit [全部]:\n{top_all_80}");

    // 2. `2 工作` in multi-repo `全部` at 120x38 (dual-pane left width < 82 => cols.repo_w == 0):
    //    both work cards AND unregistered runs must display inline `[repo]` tags.
    app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
    let work_all_120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&work_all_120, 120);
    assert!(
        work_all_120.contains("[demo-app]") && work_all_120.contains("[pi-rust]"),
        "dual-pane All view must show inline [repo] tags:\n{work_all_120}"
    );
    let unreg_line = work_all_120
        .lines()
        .find(|l| l.contains("app-loose-run"))
        .expect("unregistered app-loose-run row");
    assert!(
        unreg_line.contains("[demo-app]"),
        "unregistered run must show inline [repo] tag in multi-repo All view:\n{unreg_line}"
    );

    // 3. Press `.` to toggle to cwd repo (`pi-rust`):
    app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope.as_deref(), Some("pi-rust"));
    let p_pi = app.scoped_pulse();
    assert_eq!(p_pi.owner_open, 0);
    assert_eq!(p_pi.controller_pending, 0);
    assert_eq!(p_pi.running_runs, 1);
    assert_eq!(p_pi.queued_runs, 1);
    assert_eq!(p_pi.merged_today, 1);

    // In `2 工作` single-repo mode: redundant inline `[pi-rust]` is hidden on rows, `demo-app` excluded
    let work_pi_120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&work_pi_120, 120);
    let top_pi = work_pi_120.lines().next().expect("top bar pi");
    assert!(top_pi.contains("[pi-rust]"), "top bar missing [pi-rust] pill:\n{top_pi}");
    assert!(!top_pi.contains("本波 18:25"), "single-repo top bar must hide global wave clock:\n{top_pi}");
    let pi_unreg_line = work_pi_120
        .lines()
        .find(|l| l.contains("pi-loose-scout"))
        .expect("pi-loose-scout row");
    assert!(
        !pi_unreg_line.contains("[pi-rust]"),
        "single-repo unregistered run should hide redundant [pi-rust]:\n{pi_unreg_line}"
    );
    assert!(!work_pi_120.contains("优化应用主循环"), "demo-app leaked into pi-rust work:\n{work_pi_120}");

    // 4. `1 总览` in single-repo mode (wide + narrow): filtered logical panels, hidden global wave/ETA,
    //    shared physical resources (quota & disk health) preserved!
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    let ov_pi_120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ov_pi_120, 120);
    assert!(ov_pi_120.contains("重构内核调度器") && !ov_pi_120.contains("优化应用主循环"), "{ov_pi_120}");
    assert!(ov_pi_120.contains("pi-today-ship") && !ov_pi_120.contains("app-today-ship"), "{ov_pi_120}");
    assert!(!ov_pi_120.contains("本波 18:25") && !ov_pi_120.contains("活跃链预计 18:30"), "{ov_pi_120}");
    assert!(ov_pi_120.contains("主盘 85%") && ov_pi_120.contains("68%"), "physical resources must stay shared:\n{ov_pi_120}");

    // Narrow 80x24 keeps `[pi-rust]` pill on top bar
    let ov_pi_80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov_pi_80, 80);
    let top_pi_80 = ov_pi_80.lines().next().expect("top bar pi 80");
    assert!(top_pi_80.contains("[pi-rust]"), "narrow <92 must preserve single-repo pill:\n{top_pi_80}");

    // 5. `4 事件`: scoped to `pi-rust`, omits `[pi-rust]` on rows, `l` still toggles lane events, `L` cycles scope!
    app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    assert_eq!(app.filtered_events.len(), 1); // only seq 3 (seq 2 is hidden lane event; seq 1 demo-app & seq 4 empty repo excluded)
    let ev_pi = render_to_string(&mut app, 120, 30);
    assert_lines_fit_width(&ev_pi, 120);
    assert!(ev_pi.contains("仓:pi-rust"), "events title missing scope:\n{ev_pi}");
    let ev_row = ev_pi.lines().find(|l| l.contains("#3")).expect("seq 3 row");
    assert!(!ev_row.contains("[pi-rust]"), "single-repo event row must omit [pi-rust]:\n{ev_row}");

    // `l` on Events toggles lane events without changing repo_scope
    app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope.as_deref(), Some("pi-rust"));
    assert!(app.show_lane_events);
    assert_eq!(app.filtered_events.len(), 2);

    // Global `L` cycles scope from `pi-rust` -> `demo-app` -> `None` even from Events tab!
    app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope.as_deref(), Some("demo-app"));
    app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope, None);

    // Pressing `.` when cwd is outside any known repo keeps scope unchanged and shows toast
    app.cwd = PathBuf::from("/tmp/not-a-known-repo-at-all");
    app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
    assert_eq!(app.repo_scope, None);
    assert!(
        app.toast.as_ref().is_some_and(|(m, _)| m.contains("不在已知仓库")),
        "expected unknown cwd toast, got {:?}",
        app.toast
    );
}

#[test]
fn quota_running_agy_procs_enriches_repo_corrects_roles_and_shows_overflow_hint() {
    let raw = r#"{
        "version": 1,
        "generatedAt": "2026-11-30T10:00:00Z",
        "todayYmd": "2026-11-30",
        "repos": [
            {
                "path": "/home/dev/pi-rust",
                "label": "pi-rust",
                "runs": [
                    {"run": "20261130-090001-vis-rev-home-main", "name": "vis-rev-home-main", "state": "running", "mode": "read-only", "tier": "review", "model": "m"},
                    {"run": "20261130-090002-map-scope", "name": "map-scope", "state": "running", "mode": "read-only", "tier": "scout", "model": "m"},
                    {"run": "20261130-090003-impl-core", "name": "impl-core", "state": "running", "mode": "write", "tier": "write", "model": "m"},
                    {"run": "20261130-090004-auto-rev", "name": "auto-rev", "state": "running", "mode": "write", "tier": "write", "model": "m"}
                ]
            }
        ],
        "work": [],
        "events": [],
        "agyAccounts": {
            "active": "alpha",
            "runningAgy": [
                {"pid": 1001, "run": "20261130-090001-vis-rev-home-main", "runName": "vis-rev-home-main", "role": "author", "cmdline": "agy"},
                {"pid": 1002, "run": "20261130-090002-map-scope", "runName": "map-scope", "role": "author", "cmdline": "agy"},
                {"pid": 1003, "run": "20261130-090003-impl-core", "runName": "impl-core", "role": "author", "cmdline": "agy"},
                {"pid": 1004, "run": "20261130-090004-auto-rev", "runName": "auto-rev", "role": "reviewer", "round": "r1", "cmdline": "agy"},
                {"pid": 1005, "run": "20261130-090005-backend-review", "runName": "backend-review", "repo": "demo-app", "tier": "review", "role": "author", "cmdline": "agy"},
                {"pid": 1006, "run": "20261130-090006-no-repo", "runName": "no-repo-job", "role": "author", "cmdline": "agy"},
                {"pid": 1007, "run": "20261130-090007-extra-a", "runName": "extra-a", "repo": "demo-app", "role": "author", "cmdline": "agy"},
                {"pid": 1008, "run": "20261130-090008-extra-b", "runName": "extra-b", "repo": "demo-app", "role": "author", "cmdline": "agy"},
                {"pid": 1009, "run": "20261130-090009-extra-c", "runName": "extra-c", "repo": "demo-app", "role": "author", "cmdline": "agy"},
                {"pid": 1010, "run": "20261130-090010-extra-d", "runName": "extra-d", "repo": "demo-app", "role": "author", "cmdline": "agy"},
                {"pid": 1011, "run": "20261130-090011-extra-e", "runName": "extra-e", "repo": "demo-app", "role": "author", "cmdline": "agy"}
            ],
            "accounts": [
                {
                    "id": "alpha",
                    "email": "alpha@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-11-30T09:58:00Z",
                        "ok": true,
                        "ageSeconds": 120,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 72.0, "resetInSeconds": 300000}
                        ]
                    }
                },
                {
                    "id": "beta",
                    "email": "beta@example.test",
                    "active": false,
                    "quota": {
                        "fetchedAt": "2026-11-30T09:58:00Z",
                        "ok": true,
                        "ageSeconds": 120,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 45.0, "resetInSeconds": 300000}
                        ]
                    }
                }
            ]
        },
        "lane": {},
        "dagQueue": [],
        "merges": []
    }"#;

    let snap = delegate_tui::data::parse_snapshot_json(raw, None, None)
        .expect("parse quota procs snapshot");
    // Dual-layer enrichment verification on model data
    let procs = &snap.agy_accounts.running_agy;
    assert_eq!(procs[0].repo.as_deref(), Some("pi-rust"));
    assert_eq!(procs[0].role.as_deref(), Some("review"));
    assert_eq!(procs[1].repo.as_deref(), Some("pi-rust"));
    assert_eq!(procs[1].role.as_deref(), Some("scout"));
    assert_eq!(procs[2].repo.as_deref(), Some("pi-rust"));
    assert_eq!(procs[2].role.as_deref(), Some("author"));
    assert_eq!(procs[3].repo.as_deref(), Some("pi-rust"));
    assert_eq!(procs[3].role.as_deref(), Some("reviewer"));
    assert_eq!(procs[4].repo.as_deref(), Some("demo-app"));
    assert_eq!(procs[4].role.as_deref(), Some("review"));
    assert_eq!(procs[5].repo, None);

    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("/home/dev/pi-rust"), 5);
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));

    // Wide 160x45: enough vertical height for roles/repos + exact overflow line (11 procs > 9 max rows)
    let q160 = render_to_string(&mut app, 160, 45);
    assert_lines_fit_width(&q160, 160);
    assert!(q160.contains("本机在跑 agy 进程 (11)"), "{q160}");
    assert!(
        q160.contains("1001 · [pi-rust] vis-rev-home-main（审稿）"),
        "tier=review must render as （审稿） with [pi-rust]:\n{q160}"
    );
    assert!(
        q160.contains("1002 · [pi-rust] map-scope（侦察）"),
        "tier=scout must render as （侦察） with [pi-rust]:\n{q160}"
    );
    assert!(
        q160.contains("1003 · [pi-rust] impl-core（作者）"),
        "write run must render as （作者） with [pi-rust]:\n{q160}"
    );
    assert!(
        q160.contains("1004 · [pi-rust] auto-rev（审稿 r1）"),
        "reviewer run must render as （审稿 r1）:\n{q160}"
    );
    assert!(
        q160.contains("1005 · [demo-app] backend-review（审稿）"),
        "backend-supplied repo & tier must be consumed:\n{q160}"
    );
    assert!(
        q160.contains("1006 · no-repo-job（作者）"),
        "empty repo must omit [repo] prefix:\n{q160}"
    );
    // Overflow line must appear with exact hidden count (never silently dropped)
    let shown_count = (1001..=1011)
        .filter(|pid| q160.contains(&format!("{pid} · ")))
        .count();
    assert!(
        (6..11).contains(&shown_count),
        "expected 6..10 shown, got {shown_count}:\n{q160}"
    );
    let expected_hidden = 11 - shown_count;
    assert!(
        q160.contains(&format!("… +{expected_hidden} 更多（完整列表见 2 工作）")),
        "missing exact overflow hint (+{expected_hidden}):\n{q160}"
    );

    // Compact wide 120x28: tighter height still shows overflow hint with exact count
    let q120 = render_to_string(&mut app, 120, 28);
    assert_lines_fit_width(&q120, 120);
    let shown_120 = (1001..=1011)
        .filter(|pid| q120.contains(&format!("{pid} · ")))
        .count();
    let hidden_120 = 11 - shown_120;
    assert!(
        q120.contains(&format!("… +{hidden_120} 更多（完整列表见 2 工作）")),
        "tight height must show exact overflow hint (+{hidden_120}):\n{q120}"
    );
}

#[test]
fn external_tables_overview_work_details_and_three_widths() {
    use delegate_tui::app::{ViewTab, WorkFoldKind, WorkRow};

    let snap_raw = r###"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-01T20:25:00Z",
        "repos": [],
        "work": [
            {
                "id": "W416",
                "title": "Norvane GPU 训练队列接入",
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "state": "active",
                "focus": "监控 8.18 空卡",
                "next": "delegate table gpu-queue",
                "createdAt": "2026-12-01T10:00:00Z",
                "updatedAt": "2026-12-01T20:00:00Z",
                "stateSince": "2026-12-01T19:00:00Z"
            }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "tables": [
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "gpu-queue",
                "title": "GPU 训练队列",
                "snapshotPath": ".local/run/training-queue-state.json",
                "hook": "high",
                "refreshCmd": "uv run python scripts/train_queue.py sync-snapshot",
                "status": "ok",
                "summary": "在训 1 (8.18 5090) · 待训 3 (P0×1)",
                "stale": false,
                "error": null,
                "updatedAt": "2026-12-01T20:20:00Z",
                "ageSeconds": 300,
                "staleAfterSeconds": 900,
                "alerts": [
                    {
                        "id": "8.18-idle-p0",
                        "severity": "high",
                        "message": "8.18 RTX 5090 已空闲 12m，P0 任务 qwen3-rerank-v2 就绪待派",
                        "next": "uv run python scripts/train_queue.py dispatch --next --host 8.18",
                        "workId": "W416",
                        "detailPath": ".local/run/train-queue/qwen3-rerank-v2.yaml",
                        "active": true,
                        "snoozed": false,
                        "claimed": false
                    }
                ],
                "rows": [
                    {
                        "id": "T042",
                        "title": "qwen3-rerank-v2 hard-neg SFT",
                        "state": "ready",
                        "focus": "P0 · 需 ≥24G · 预计 2.5h",
                        "next": "uv run python scripts/train_queue.py dispatch T042 --host 8.18",
                        "workId": "W416",
                        "detail": "## 训练配置\n- **超参**：`lr=2e-5`, bs=64\n- 数据集：128k pairs",
                        "detailPath": "configs/train/qwen3_rerank_v2.yaml"
                    },
                    {
                        "id": "T041",
                        "title": "qwen3-rerank-v1 eval",
                        "state": "active",
                        "focus": "8.18 step 1200/5000",
                        "next": "uv run python scripts/train_queue.py logs T041"
                    },
                    {
                        "id": "T030",
                        "title": "等待前置清洗",
                        "state": "blocked",
                        "focus": "等待数据清洗",
                        "next": ""
                    },
                    {
                        "id": "T020",
                        "title": "周末消融实验",
                        "state": "deferred",
                        "focus": "延后至周末",
                        "next": ""
                    },
                    {
                        "id": "T010",
                        "title": "基线模型 SFT",
                        "state": "done",
                        "focus": "NDCG@10=0.892",
                        "next": ""
                    }
                ]
            },
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "qa-stale",
                "title": "过旧 QA 表",
                "snapshotPath": ".local/run/qa.json",
                "hook": "normal",
                "refreshCmd": "scripts/sync_qa.sh",
                "status": "stale",
                "summary": "待回归 2 项",
                "stale": true,
                "error": null,
                "updatedAt": "2026-12-01T14:00:00Z",
                "ageSeconds": 22800,
                "staleAfterSeconds": 3600,
                "alerts": [
                    {
                        "id": "stale-alert",
                        "severity": "high",
                        "message": "过期假告警不应上总览",
                        "next": "noop",
                        "active": false,
                        "snoozed": false,
                        "claimed": false
                    }
                ],
                "rows": []
            },
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "broken-tbl",
                "title": "损坏快照表",
                "snapshotPath": ".local/run/broken.json",
                "hook": "normal",
                "status": "invalid",
                "summary": "",
                "stale": false,
                "error": "JSON 解析失败：expected value at line 1 column 2",
                "updatedAt": null,
                "alerts": [],
                "rows": []
            }
        ],
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "stalePending": 0,
            "runningRuns": 0,
            "queuedRuns": 0,
            "workActivePool": 1,
            "workDeferred": 0,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": false,
            "p0Alert": true
        },
        "alerts": [
            {
                "level": "P0",
                "kind": "table_alert",
                "label": "外挂表·GPU 训练队列",
                "message": "8.18 RTX 5090 已空闲 12m，P0 任务 qwen3-rerank-v2 就绪待派 → 按 2 查看",
                "targetTab": 2,
                "targetId": "table::/home/dev/norvane::gpu-queue"
            }
        ]
    }"###;

    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/norvane")),
    )
    .expect("snapshot with external tables parses");
    assert_eq!(snap.tables.len(), 3);

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/norvane"),
        5,
    );
    app.tab = ViewTab::Overview;

    // 1. Overview across 80x24, 120x38, 160x45: strict 4-tab bar + global alert bar + 需要关注 table alert
    for (cols, rows) in [(80u16, 24u16), (120, 38), (160, 45)] {
        let ov = render_to_string(&mut app, cols, rows);
        assert_lines_fit_width(&ov, cols as usize);
        assert!(
            !ov.contains("5 外挂表") && !ov.contains("5表"),
            "must NOT add a 5th top tab at {cols}x{rows}:\n{ov}"
        );
        assert!(
            ov.contains("[外挂表] GPU 训练队列"),
            "overview 需要关注 must render [外挂表] <title> at {cols}x{rows}:\n{ov}"
        );
        assert!(
            ov.contains("8.18 RTX 5090"),
            "overview 需要关注 must include alert message at {cols}x{rows}:\n{ov}"
        );
        assert!(
            !ov.contains("过期假告警不应上总览"),
            "stale table alert must NOT appear in overview at {cols}x{rows}:\n{ov}"
        );
        if cols >= 120 {
            assert!(
                ov.contains("下一步：") && ov.contains("外挂表·GPU 训练队列"),
                "wide overview must show next hint and top global alert bar at {cols}x{rows}:\n{ov}"
            );
        }
    }

    // 2. Press Enter on the overview TableAlert -> jumps to `2 工作` and selects `gpu-queue` header
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Work);
    assert_eq!(
        app.selected_external_table_header().map(|t| t.id.as_str()),
        Some("gpu-queue")
    );

    // 3. Work tab with `gpu-queue` header selected: verify tree + table header detail pane + default folded rows
    for (cols, rows) in [(80u16, 24u16), (120, 38), (160, 45)] {
        let wk = render_to_string(&mut app, cols, rows);
        assert_lines_fit_width(&wk, cols as usize);
        assert!(
            wk.contains("▾ 外挂表 3 张"),
            "external tables group must default-expand when active/alerting at {cols}x{rows}:\n{wk}"
        );
        assert!(
            wk.contains("[gpu-queue] GPU 训练队列")
                && wk.contains("T042")
                && wk.contains("T041")
                && wk.contains("已折叠 3 条"),
            "tree must show table header, active rows, and folded 3 blocked/deferred/done rows at {cols}x{rows}:\n{wk}"
        );
        assert!(
            !wk.contains("T030") && !wk.contains("T020") && !wk.contains("T010"),
            "blocked/deferred/done rows must stay folded by default at {cols}x{rows}:\n{wk}"
        );
        if cols >= 120 {
            assert!(
                wk.contains("在训 1 (8.18 5090)")
                    && wk.contains("2026-12-01T20:20:00Z")
                    && wk.contains("告警 (1)"),
                "header detail pane must show summary, updatedAt, and alerts[] at {cols}x{rows}:\n{wk}"
            );
        }
    }

    // 4. Select row `T042` -> right detail pane renders Markdown detail (no raw `**`), focus, next, and 原文：<detailPath>
    let row_t042_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::ExternalTableRow { table_idx: 0, row_idx: 0 }))
        .expect("T042 row present");
    app.selected_work_row = Some(row_t042_idx);
    let row_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&row_screen, 120);
    assert!(
        row_screen.contains("外挂表行 · GPU 训练队列 · T042")
            && row_screen.contains("P0 · 需 ≥24G")
            && row_screen.contains("dispatch T042")
            && row_screen.contains("训练配置")
            && row_screen.contains("超参")
            && !row_screen.contains("**超参**")
            && row_screen.contains("原文：configs/train/qwen3_rerank_v2.yaml"),
        "row detail pane must render markdown detail, focus, next, and 原文：<detailPath>:\n{row_screen}"
    );

    // 5. Expand folded blocked/deferred/done rows via Space
    let fold_rows_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::ExternalTableFoldedRows { table_idx: 0, count: 3, expanded: false }))
        .expect("folded rows toggle present");
    app.selected_work_row = Some(fold_rows_idx);
    app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let expanded_screen = render_to_string(&mut app, 120, 38);
    assert!(
        expanded_screen.contains("T030")
            && expanded_screen.contains("T020")
            && expanded_screen.contains("T010"),
        "expanding folded rows must reveal blocked/deferred/done rows:\n{expanded_screen}"
    );

    // 6. Select stale table header -> shows 过旧提示 & 过旧静默 alert
    let stale_hdr_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::ExternalTableHeader { table_idx: 1, .. }))
        .expect("qa-stale header");
    app.selected_work_row = Some(stale_hdr_idx);
    let stale_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&stale_screen, 120);
    assert!(
        stale_screen.contains("快照过旧") && stale_screen.contains("过旧静默"),
        "stale table detail must indicate stale timestamp and suppressed alerts:\n{stale_screen}"
    );

    // 7. Select broken snapshot header -> shows 快照异常 and parse error without crashing
    let broken_hdr_idx = app
        .work_rows
        .iter()
        .position(|r| matches!(r, WorkRow::ExternalTableHeader { table_idx: 2, .. }))
        .expect("broken-tbl header");
    app.selected_work_row = Some(broken_hdr_idx);
    let broken_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&broken_screen, 120);
    assert!(
        broken_screen.contains("快照异常") && broken_screen.contains("JSON 解析失败"),
        "broken table detail must display parse error:\n{broken_screen}"
    );

    // Verify fold toggle variant exists
    assert!(app.work_rows.iter().any(|r| matches!(
        r,
        WorkRow::FoldToggle {
            kind: WorkFoldKind::ExternalTables,
            ..
        }
    )));
}

#[test]
fn external_tables_normal_only_and_empty_quiet_zero_noise() {
    use delegate_tui::app::ViewTab;

    // Case A: Empty quiet table -> zero noise in Overview AND Work
    let empty_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-01T20:25:00Z",
        "repos": [],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "tables": [
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "empty-tbl",
                "title": "空表",
                "status": "ok",
                "summary": "",
                "stale": false,
                "error": null,
                "updatedAt": "2026-12-01T20:20:00Z",
                "alerts": [],
                "rows": []
            }
        ],
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "stalePending": 0,
            "runningRuns": 0,
            "queuedRuns": 0,
            "workActivePool": 0,
            "workDeferred": 0,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": false,
            "p0Alert": false
        },
        "alerts": []
    }"#;
    let snap_empty = delegate_tui::data::parse_snapshot_json(
        empty_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/norvane")),
    )
    .expect("empty table snapshot parses");
    let mut app_empty = App::new(
        snap_empty,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/norvane"),
        5,
    );
    app_empty.tab = ViewTab::Overview;
    let ov_empty = render_to_string(&mut app_empty, 120, 38);
    assert_lines_fit_width(&ov_empty, 120);
    assert!(
        ov_empty.contains("当前无阻塞") && !ov_empty.contains("外挂表"),
        "empty quiet table must produce zero noise in Overview:\n{ov_empty}"
    );
    app_empty.tab = ViewTab::Work;
    let wk_empty = render_to_string(&mut app_empty, 120, 38);
    assert_lines_fit_width(&wk_empty, 120);
    assert!(
        !wk_empty.contains("外挂表"),
        "empty quiet table must produce zero noise in Work:\n{wk_empty}"
    );

    // Case B: Normal table with active row and zero alerts -> Overview has zero alert placeholder, Work shows table & row
    let normal_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-01T20:25:00Z",
        "repos": [],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "tables": [
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "release-board",
                "title": "发版检查表",
                "status": "ok",
                "summary": "进行中 1 · 完成 1",
                "stale": false,
                "error": null,
                "updatedAt": "2026-12-01T20:24:00Z",
                "alerts": [],
                "rows": [
                    {
                        "id": "R01",
                        "title": "canary 灰度验证",
                        "state": "verify",
                        "focus": "错误率 0.00%",
                        "next": "scripts/release.sh promote"
                    },
                    {
                        "id": "R00",
                        "title": "构建镜像",
                        "state": "done",
                        "focus": "sha256:abc",
                        "next": ""
                    }
                ]
            }
        ],
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "stalePending": 0,
            "runningRuns": 0,
            "queuedRuns": 0,
            "workActivePool": 0,
            "workDeferred": 0,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": false,
            "p0Alert": false
        },
        "alerts": []
    }"#;
    let snap_norm = delegate_tui::data::parse_snapshot_json(
        normal_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/norvane")),
    )
    .expect("normal table snapshot parses");
    let mut app_norm = App::new(
        snap_norm,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/norvane"),
        5,
    );
    app_norm.tab = ViewTab::Overview;
    let ov_norm = render_to_string(&mut app_norm, 120, 38);
    assert_lines_fit_width(&ov_norm, 120);
    assert!(
        ov_norm.contains("当前无阻塞") && !ov_norm.contains("[外挂表]"),
        "normal table without alerts must leave Overview 需要关注 zero-placeholder:\n{ov_norm}"
    );
    app_norm.tab = ViewTab::Work;
    let wk_norm = render_to_string(&mut app_norm, 120, 38);
    assert_lines_fit_width(&wk_norm, 120);
    assert!(
        wk_norm.contains("▾ 外挂表 1 张")
            && wk_norm.contains("[release-board] 发版检查表")
            && wk_norm.contains("R01")
            && wk_norm.contains("待闭环")
            && wk_norm.contains("已折叠 1 条")
            && !wk_norm.contains("R00"),
        "normal table with active row must expand in Work and fold done rows:\n{wk_norm}"
    );
}

#[test]
fn overview_attention_card_scrolls_2line_table_alerts_and_reveals_trailing_pending_run() {
    use delegate_tui::app::{OverviewFocus, ViewTab};

    // Populate enough active work items & running runs so `120x38` constrains the attention card
    // height (`inner_h = 4`), then place 2 two-line TableAlerts (4 visual lines) + 1 PendingRun
    // (total 3 entries, 5 visual lines) to verify visual-line scrolling & pagination indicator.
    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-01T20:25:00Z",
        "repos": [
            {
                "path": "/home/dev/norvane",
                "runsDir": "/home/dev/norvane/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261201-200000-trailing-pending",
                        "name": "trailing-pending-fix",
                        "mode": "write",
                        "state": "delivered",
                        "applied": false,
                        "finishedAt": "2026-12-01T20:15:00Z",
                        "ageSeconds": 600,
                        "finishedAgoSeconds": 600,
                        "changes": { "files": 2, "added": 18, "deleted": 4 }
                    },
                    { "run": "20261201-201000-live-1", "name": "live-job-1", "mode": "write", "state": "running", "ageSeconds": 120 },
                    { "run": "20261201-201100-live-2", "name": "live-job-2", "mode": "write", "state": "running", "ageSeconds": 110 },
                    { "run": "20261201-201200-live-3", "name": "live-job-3", "mode": "write", "state": "running", "ageSeconds": 100 },
                    { "run": "20261201-201300-live-4", "name": "live-job-4", "mode": "write", "state": "running", "ageSeconds": 90 },
                    { "run": "20261201-201400-live-5", "name": "live-job-5", "mode": "write", "state": "running", "ageSeconds": 80 },
                    { "run": "20261201-201500-live-6", "name": "live-job-6", "mode": "write", "state": "running", "ageSeconds": 70 }
                ]
            }
        ],
        "work": [
            { "id": "W101", "title": "推进项 1", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "active", "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W102", "title": "推进项 2", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "active", "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W103", "title": "推进项 3", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "active", "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W104", "title": "推进项 4", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "ready",  "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W105", "title": "推进项 5", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "ready",  "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W106", "title": "推进项 6", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "ready",  "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W107", "title": "推进项 7", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "ready",  "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" },
            { "id": "W108", "title": "推进项 8", "repo": "/home/dev/norvane", "repoLabel": "norvane", "state": "ready",  "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-01T20:00:00Z", "stateSince": "2026-12-01T19:00:00Z" }
        ],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "tables": [
            {
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "id": "gpu-queue",
                "title": "GPU 训练队列",
                "status": "ok",
                "summary": "待训 2",
                "stale": false,
                "error": null,
                "updatedAt": "2026-12-01T20:20:00Z",
                "alerts": [
                    {
                        "id": "a1",
                        "severity": "high",
                        "message": "8.18 空闲告警一",
                        "next": "uv run python scripts/train_queue.py dispatch T1",
                        "active": true
                    },
                    {
                        "id": "a2",
                        "severity": "high",
                        "message": "8.19 空闲告警二",
                        "next": "uv run python scripts/train_queue.py dispatch T2",
                        "active": true
                    }
                ],
                "rows": []
            }
        ],
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 1,
            "stalePending": 0,
            "runningRuns": 6,
            "queuedRuns": 0,
            "workActivePool": 8,
            "workDeferred": 0,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": false,
            "p0Alert": true
        },
        "alerts": [
            {
                "level": "P0",
                "kind": "table_alert",
                "label": "外挂表·GPU 训练队列",
                "message": "8.18 空闲告警一 → 按 2 查看",
                "targetTab": 2,
                "targetId": "table::/home/dev/norvane::gpu-queue"
            }
        ]
    }"#;

    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/norvane")),
    )
    .expect("snapshot parses");
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/norvane"),
        5,
    );
    app.tab = ViewTab::Overview;
    app.overview_focus = OverviewFocus::Attention;
    assert_eq!(app.overview_attention_entries().len(), 3);

    // 1. Initially at sel=0: the 2 two-line TableAlerts fill the 4-line card, showing `1-2/3`.
    let top_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&top_screen, 120);
    assert!(
        top_screen.contains("8.18 空闲告警一")
            && top_screen.contains("8.19 空闲告警二")
            && top_screen.contains("1-2/3"),
        "top window must render both 2-line TableAlerts and 1-2/3 scroll hint:\n{top_screen}"
    );
    assert!(
        !top_screen.contains("trailing-pending-fix"),
        "3rd entry should be scrolled below the 4-line window initially:\n{top_screen}"
    );

    // 2. Press `j` twice to select entry 2 (trailing PendingRun): must scroll to 1 and reveal it.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.overview_attention_sel, 2);
    let scrolled_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&scrolled_screen, 120);
    assert_eq!(
        app.overview_attention_scroll, 1,
        "scroll must advance by visual lines to reveal the 3rd entry"
    );
    assert!(
        scrolled_screen.contains("trailing-pending-fix")
            && scrolled_screen.contains("8.19 空闲告警二")
            && scrolled_screen.contains("2-3/3"),
        "scrolled window must reveal trailing PendingRun and show 2-3/3 hint:\n{scrolled_screen}"
    );

    // 3. Press `k` twice back to sel=0: scroll returns to 0 and shows 1-2/3 again.
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    assert_eq!(app.overview_attention_sel, 0);
    let back_screen = render_to_string(&mut app, 120, 38);
    assert_eq!(app.overview_attention_scroll, 0);
    assert!(
        back_screen.contains("8.18 空闲告警一") && back_screen.contains("1-2/3"),
        "scrolling back up must restore 1-2/3 window:\n{back_screen}"
    );
}

#[test]
fn auth_failed_backup_and_colab_render_in_topbar_overview_and_quota_and_clear() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::colab::ColabState;
    use delegate_tui::model::AccountRow;

    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-02T01:00:00Z",
        "repos": [],
        "work": [],
        "events": [],
        "agyAccounts": {
            "active": "primary",
            "mode": "auto",
            "autoSwitch": {
                "enabled": true,
                "mode": "auto",
                "poolSummary": {
                    "gemini": {"pool": "gemini", "label": "Gemini", "current": "primary", "selected": "primary", "tier": "green", "tierLabel": "绿", "wouldSwitch": false, "reason": "保持"}
                }
            },
            "accounts": [
                {
                    "id": "primary",
                    "email": "primary@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-12-02T00:55:00Z",
                        "fetchedEpoch": 1796172900,
                        "ageSeconds": 300,
                        "ok": true,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 88.0, "resetInSeconds": 86400}
                        ],
                        "unknownLines": []
                    }
                },
                {
                    "id": "guimondbuchinsky",
                    "email": "backup@example.test",
                    "active": false,
                    "quota": {
                        "fetchedAt": "",
                        "fetchedEpoch": 0,
                        "ageSeconds": 120,
                        "ok": false,
                        "authFailedEpoch": 1796173080,
                        "authFailedAt": "2026-12-02T00:58:00Z",
                        "lastError": "HTTP 401 Unauthorized: invalid_grant",
                        "entries": [],
                        "unknownLines": []
                    }
                }
            ]
        },
        "pulse": {
            "ownerOpen": 0,
            "controllerPending": 0,
            "stalePending": 0,
            "runningRuns": 0,
            "queuedRuns": 0,
            "workActivePool": 0,
            "workDeferred": 0,
            "workTimed": 0,
            "mergedToday": 0,
            "pendingHasUrgent": false,
            "quotaAlert": true,
            "p0Alert": true
        },
        "alerts": [
            {
                "level": "P0",
                "kind": "auth_failed",
                "label": "登录失效",
                "message": "agy 账号 guimondbuchinsky 登录已失效 → 运行 delegate agy login guimondbuchinsky",
                "targetTab": 3,
                "targetId": "guimondbuchinsky"
            }
        ]
    }"#;

    let snap = delegate_tui::data::parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/proj")),
    )
    .expect("snapshot parses");
    assert_eq!(snap.agy_accounts.accounts.len(), 2);
    assert!(
        snap.agy_accounts.accounts[1].is_auth_failed(),
        "backup slot with fetchedEpoch==0 and authFailedEpoch>0 must parse as auth_failed"
    );

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/proj"),
        5,
    );
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(12000),
        rate_per_hr_x100: 0,
        active_assignments: 0,
        auth_failed_accounts: vec!["colab-bk".to_string()],
        ..ColabState::default()
    });

    // 1. Overview tab shows top alert strip + quota card auth-failed line + Colab capsule.
    app.tab = ViewTab::Overview;
    let ov_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&ov_screen, 120);
    assert!(
        ov_screen.contains("登录失效")
            && ov_screen.contains("guimondbuchinsky")
            && ov_screen.contains("delegate agy login guimondbuchinsky"),
        "Overview must highlight expired backup account and exact login command:\n{ov_screen}"
    );
    assert!(
        ov_screen.contains("Colab") && ov_screen.contains("colab-bk"),
        "Overview must highlight expired Colab account:\n{ov_screen}"
    );

    // 2. Quota tab shows red badge + detail pane with exact re-login command for backup slot.
    app.tab = ViewTab::Quota;
    // Select the `guimondbuchinsky` slot row.
    if let Some(pos) = app.filtered_accounts.iter().position(|r| {
        matches!(r, AccountRow::Slot(i) if app.snapshot.agy_accounts.accounts[*i].id == "guimondbuchinsky")
    }) {
        app.selected_account = Some(pos);
    }
    let q_screen = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&q_screen, 120);
    assert!(
        q_screen.contains("⚠ 失效")
            && q_screen.contains("登录已失效")
            && q_screen.contains("delegate agy login guimondbuchinsky"),
        "Quota tab must display auth-failed badge and exact login command:\n{q_screen}"
    );
    assert!(
        q_screen.contains("delegate colab login colab-bk"),
        "Quota tab Colab detail must display exact colab login command:\n{q_screen}"
    );

    // 3. Clearing authFailedEpoch and alerts removes all auth-failure indicators.
    if let Some(q) = app.snapshot.agy_accounts.accounts[1].quota.as_mut() {
        q.auth_failed_epoch = 0;
        q.auth_failed_at = None;
        q.last_error = None;
        q.ok = true;
    }
    app.snapshot.alerts.clear();
    if let Some(p) = app.snapshot.pulse.as_mut() {
        p.p0_alert = false;
        p.quota_alert = false;
    }
    if let Some(c) = app.colab.as_mut() {
        c.auth_failed_accounts.clear();
    }
    let clean_screen = render_to_string(&mut app, 120, 38);
    assert!(
        !clean_screen.contains("登录已失效") && !clean_screen.contains("⚠ 失效"),
        "clearing authFailedEpoch must clear all TUI auth-failure warnings:\n{clean_screen}"
    );
}

#[test]
fn w450_work_tab_six_display_and_metric_fixes() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::data::parse_snapshot_json;
    use delegate_tui::model::format_iso_local_short;

    let snap_raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-01T17:48:00Z",
        "seq": 100,
        "repos": [
            {
                "repo": "/home/dev/norvane",
                "name": "norvane",
                "runs": [
                    {
                        "run": "20261201-172000-w439-product-fix",
                        "name": "w439-product-fix",
                        "state": "running",
                        "mode": "write",
                        "tier": "write",
                        "workId": "W439",
                        "startedAt": "2026-12-01T17:20:00Z",
                        "ageSeconds": 1680,
                        "promptProtectedPaths": ["crates/core/"],
                        "activity": {
                            "kind": "running_command",
                            "cmd": "delegate lane cargo test -p core"
                        },
                        "usage": {"totalTokens": 1250000}
                    }
                ]
            }
        ],
        "work": [
            {
                "id": "W439",
                "title": "产品链路修复",
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "state": "active",
                "stateSince": "2026-12-01T17:20:00Z",
                "brief": "/tmp/w439.md",
                "focus": "跑命令 28m",
                "runs": ["20261201-172000-w439-product-fix"]
            },
            {
                "id": "W440",
                "title": "合入后待人工闭环",
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "state": "verify",
                "applied": true,
                "stateSince": "2026-12-01T17:30:00Z",
                "brief": "/tmp/w440.md",
                "focus": "已合入待结项 · 待验(核对演示环境)",
                "eta": {"focusBadge": "等13:23", "compactBadge": "等13:23", "stoppedClock": false}
            },
            {
                "id": "W448",
                "title": "待补任务A",
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "state": "ready",
                "stateSince": "2026-12-01T17:42:00Z",
                "focus": "缺说明 6m"
            },
            {
                "id": "W449",
                "title": "待补任务B",
                "repo": "/home/dev/norvane",
                "repoLabel": "norvane",
                "state": "ready",
                "stateSince": "2026-12-01T07:48:00Z",
                "focus": "缺说明 10h"
            }
        ],
        "dagQueue": [
            {
                "name": "stale-old-1",
                "status": "dispatched",
                "repo": "/home/dev/norvane",
                "runId": "20261129-010000-stale-1",
                "dispatchedAt": "2026-11-29T01:00:00Z",
                "createdAt": "2026-11-29T00:30:00Z"
            },
            {
                "name": "cancelled-old",
                "status": "cancelled",
                "repo": "/home/dev/norvane",
                "createdAt": "2026-12-01T17:00:00Z"
            }
        ],
        "agyAccounts": {
            "active": "daniel-primary",
            "accounts": [
                {
                    "id": "daniel-primary",
                    "email": "daniel@example.test",
                    "active": true,
                    "quota": {
                        "fetchedAt": "2026-12-01T17:47:00Z",
                        "ok": true,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini Models", "window": "weekly", "remainingPct": 84.0, "resetInSeconds": 432000}
                        ]
                    }
                }
            ]
        },
        "events": [],
        "lane": {},
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(
        snap_raw,
        Some(Path::new("/home/dev")),
        Some(Path::new("/home/dev/norvane")),
    )
    .expect("snapshot parses");
    let today_ymd = snap.today_ymd.clone();
    let expected_local_w448 =
        format_iso_local_short("2026-12-01T17:42:00Z", &today_ymd).expect("local fmt");

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/norvane"),
        5,
    );
    app.tab = ViewTab::Work;

    // Wide 160x38 and dual-pane 120x38 checks
    let screen_120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&screen_120, 120);

    // Bug 1: `缺说明` must appear only once on W448 & W449 (and stale 10h not repeated on W449).
    let w448_row = screen_120
        .lines()
        .find(|l| l.contains("W448"))
        .expect("W448 row visible");
    assert_eq!(
        w448_row.matches("缺说明").count(),
        1,
        "W448 must not duplicate 缺说明:\n{w448_row}"
    );
    assert!(
        w448_row.contains("缺说明 6m"),
        "W448 should keep 缺说明 6m:\n{w448_row}"
    );
    let w449_row = screen_120
        .lines()
        .find(|l| l.contains("W449"))
        .expect("W449 row visible");
    assert_eq!(
        w449_row.matches("缺说明").count(),
        1,
        "W449 must not duplicate 缺说明:\n{w449_row}"
    );
    assert_eq!(
        w449_row.matches("10h").count(),
        1,
        "W449 must not duplicate 10h alongside 停 10h:\n{w449_row}"
    );

    // Bug 2: running sub-row keeps command snippet in `[...]` and separates `保?` outside it.
    let screen_160 = render_to_string(&mut app, 160, 38);
    assert_lines_fit_width(&screen_160, 160);
    let run_row = screen_160
        .lines()
        .find(|l| l.contains("w439-product"))
        .expect("running sub-row visible");
    assert!(
        run_row.contains("保?"),
        "running sub-row must show protect badge:\n{run_row}"
    );
    assert!(
        !run_row.contains("保?]"),
        "protect badge must NOT be glued inside command brackets:\n{run_row}"
    );
    assert!(
        run_row.contains("[cargo test") && run_row.contains("] 保?"),
        "command bracket and protect badge must be cleanly separated:\n{run_row}"
    );

    // Bug 3: stale >24h dispatched-only dagQueue is hidden by default (and shown as 历史已派 under show_all).
    assert!(
        !screen_120.contains("续派队列") && !screen_120.contains("历史已派"),
        "stale >24h dispatched queue must be hidden by default:\n{screen_120}"
    );
    app.show_all = true;
    app.rebuild_work_rows(None);
    let screen_all = render_to_string(&mut app, 160, 38);
    assert!(
        screen_all.contains("历史已派 1 条") && screen_all.contains("stale-old-1"),
        "show_all should reveal stale dispatched entry under 历史已派:\n{screen_all}"
    );
    assert!(
        !screen_all.contains("cancelled-old"),
        "cancelled dagQueue item must stay hidden:\n{screen_all}"
    );
    app.show_all = false;
    app.rebuild_work_rows(None);

    // Bug 5: selecting W448 displays local time in right-hand WorkCard, not raw UTC `2026-12-01T17:42:00`.
    assert!(app.jump_to_work_id("W448"));
    let screen_w448_sel = render_to_string(&mut app, 140, 38);
    assert!(
        screen_w448_sel.contains(&format!("自 {expected_local_w448}")),
        "right work card should format stateSince in local time (`自 {expected_local_w448}`):\n{screen_w448_sel}"
    );
    assert!(
        !screen_w448_sel.contains("2026-12-01T17:42:00"),
        "right work card must not render raw UTC ISO timestamp:\n{screen_w448_sel}"
    );

    // Bug 6a: top bar stays masked `★dan… 周84%` by default, shows full name when revealed via `i`.
    let top_line_masked = screen_120.lines().next().unwrap_or("");
    assert!(
        top_line_masked.contains("★dan… 周84%"),
        "top bar should keep 3-char mask by default:\n{top_line_masked}"
    );
    assert!(
        !top_line_masked.contains("daniel-primary"),
        "unrevealed account must not leak full id in top bar:\n{top_line_masked}"
    );
    app.revealed_accounts.insert("daniel-primary".to_string());
    let screen_revealed = render_to_string(&mut app, 160, 38);
    let top_line_revealed = screen_revealed.lines().next().unwrap_or("");
    assert!(
        top_line_revealed.contains("★daniel-primary 周84%"),
        "revealed account should show full name in top bar:\n{top_line_revealed}"
    );
    app.revealed_accounts.clear();

    // Bug 6b: verify item under 120-col dual pane shows `已合入` cleanly with `等13:23`, never `已…`.
    let w440_row = screen_120
        .lines()
        .find(|l| l.contains("W440") && l.contains("待闭环"))
        .expect("W440 row visible");
    let w440_left = w440_row.split('│').nth(1).unwrap_or(w440_row);
    assert!(
        w440_left.contains("已合入") && w440_left.contains("等13:23"),
        "narrow verify row should shorten 已合入待结项 to 已合入 alongside 等13:23:\n{w440_row}"
    );
    assert!(
        !w440_left.contains("已…") && !w440_left.contains("已..."),
        "narrow verify row must not truncate to single-char 已…:\n{w440_row}"
    );

    // Compact (64 cols) check for Bug 1 as well
    let screen_compact = render_to_string(&mut app, 64, 30);
    assert_lines_fit_width(&screen_compact, 64);
    let compact_w448_lines: String = screen_compact
        .lines()
        .filter(|l| l.contains("W448") || l.contains("待补任务A"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        compact_w448_lines.matches("缺说明").count(),
        1,
        "compact W448 must not duplicate 缺说明:\n{compact_w448_lines}"
    );
}

#[test]
fn colab_multi_account_concurrency_renders_in_topbar_and_quota_card_without_breaking_single() {
    use delegate_tui::app::ViewTab;
    use delegate_tui::colab::{ColabAccountState, ColabSession, ColabState};

    let mut app = make_sample_app();
    app.tab = ViewTab::Quota;
    app.colab = Some(ColabState {
        cli_available: true,
        balance_x100: Some(498_000),
        rate_per_hr_x100: 392,
        active_assignments: 2,
        total_capacity: Some(6),
        accounts: vec![
            ColabAccountState {
                id: "acc1".to_string(),
                label: Some("主号".to_string()),
                balance_x100: 240_000,
                rate_per_hr_x100: 196,
                active_assignments: 1,
                max_concurrent: 2,
                ..ColabAccountState::default()
            },
            ColabAccountState {
                id: "acc2".to_string(),
                balance_x100: 158_000,
                rate_per_hr_x100: 196,
                active_assignments: 1,
                max_concurrent: 2,
                ..ColabAccountState::default()
            },
            ColabAccountState {
                id: "acc3".to_string(),
                balance_x100: 100_000,
                rate_per_hr_x100: 0,
                active_assignments: 0,
                max_concurrent: 2,
                ..ColabAccountState::default()
            },
        ],
        sessions: vec![ColabSession {
            name: "train-l4".to_string(),
            gpu: "L4".to_string(),
            account: Some("acc1".to_string()),
            run_name: Some("exp-m1".to_string()),
            step: Some(800),
            status: "running".to_string(),
            from_status_file: true,
            ..ColabSession::default()
        }],
        ..ColabState::default()
    });

    // 1. Healthy 3-account 2/6 concurrency renders `Colab 2/6 · 4980 CU` in top bar and per-account
    // breakdown in Quota tab Colab card across 120x38 and 160x45.
    let q160 = render_to_string(&mut app, 160, 45);
    assert_lines_fit_width(&q160, 160);
    assert!(
        q160.contains("Colab 2/6 · 4980 CU"),
        "160-col top bar must show multi-account concurrency & total CU:\n{q160}"
    );
    assert!(
        q160.contains("并发 2/6")
            && q160.contains("acc1(主号)")
            && q160.contains("acc2")
            && q160.contains("acc3")
            && q160.contains("1/2")
            && q160.contains("0/2"),
        "160-col quota Colab card must show multi-account concurrency & per-account rows:\n{q160}"
    );

    let q120 = render_to_string(&mut app, 120, 38);
    assert_lines_fit_width(&q120, 120);
    assert!(
        q120.contains("Colab 2/6"),
        "120-col top bar must preserve multi-account Colab 2/6:\n{q120}"
    );
    assert!(
        q120.contains("并发 2/6") && q120.contains("acc1"),
        "120-col quota Colab card missing multi-account breakdown:\n{q120}"
    );

    // 2. When one slot drops login, top bar & Quota card surface auth-failure warning + exact command.
    if let Some(ref mut c) = app.colab {
        c.accounts[2].auth_failed = true;
        c.auth_failed_accounts = vec!["acc3".to_string()];
    }
    let q_auth = render_to_string(&mut app, 160, 45);
    assert!(
        q_auth.contains("Colab 2/6 ⚠ 登录失效(acc3)"),
        "top bar must show concurrency + auth-failed slot:\n{q_auth}"
    );
    assert!(
        q_auth.contains("delegate colab login acc3"),
        "quota card must show exact login command for expired slot:\n{q_auth}"
    );
}

#[test]
fn auto_mode_load_balance_clarity_in_overview_quota_and_narrow() {
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "generatedAt": "2026-12-02T04:00:00Z",
        "repos": [{"repo": "/home/dev/repo-alpha", "runs": []}],
        "agyAccounts": {
            "active": "alpha",
            "mode": "auto",
            "selected": "auto",
            "liveDrifted": false,
            "quotaAgeSeconds": 120,
            "runningAgy": [
                {"pid": 1001, "account": "beta", "run": "r-b1", "role": "write", "cmdline": "agy -p"},
                {"pid": 1002, "account": "beta", "run": "r-b2", "role": "scout", "cmdline": "agy -p"},
                {"pid": 1003, "account": "gamma", "run": "r-g1", "role": "review", "cmdline": "agy -p"}
            ],
            "autoSwitch": {
                "enabled": true,
                "mode": "auto",
                "fiveHourMinPct": 20,
                "weeklyMinPct": 10,
                "refreshMinutes": 15,
                "perRunReservePct": 5,
                "loadBalanceFiveHourGapPct": 20,
                "poolCurrent": {"gemini": "beta", "claude_gpt": "gamma"},
                "poolSummary": {
                    "gemini": {
                        "pool": "gemini",
                        "label": "Gemini",
                        "current": "beta",
                        "selected": "alpha",
                        "tier": "green",
                        "tierLabel": "绿",
                        "wouldSwitch": true,
                        "reason": "并发负载均衡：beta 绿档（在跑 2），分流至同档 alpha（在跑 0）"
                    },
                    "claude_gpt": {
                        "pool": "claude_gpt",
                        "label": "Claude/GPT",
                        "current": "gamma",
                        "selected": "alpha",
                        "tier": "green",
                        "tierLabel": "绿",
                        "wouldSwitch": true,
                        "reason": "并发负载均衡：gamma 绿档（在跑 1），分流至同档 alpha（在跑 0）"
                    }
                }
            },
            "accounts": [
                {
                    "id": "alpha",
                    "email": "alpha@example.test",
                    "active": true,
                    "fileCount": 5,
                    "quota": {
                        "ok": true,
                        "fetchedEpoch": 1796184000,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini", "window": "fiveHour", "remainingPct": 95.0, "resetInSeconds": 12000},
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 88.0, "resetInSeconds": 400000}
                        ]
                    }
                },
                {
                    "id": "beta",
                    "email": "beta@example.test",
                    "active": false,
                    "fileCount": 5,
                    "quota": {
                        "ok": true,
                        "fetchedEpoch": 1796184000,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini", "window": "fiveHour", "remainingPct": 60.0, "resetInSeconds": 12000},
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 70.0, "resetInSeconds": 400000}
                        ]
                    }
                },
                {
                    "id": "gamma",
                    "email": "gamma@example.test",
                    "active": false,
                    "fileCount": 5,
                    "quota": {
                        "ok": true,
                        "fetchedEpoch": 1796184000,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini", "window": "fiveHour", "remainingPct": 80.0, "resetInSeconds": 12000},
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 75.0, "resetInSeconds": 400000}
                        ]
                    }
                },
                {
                    "id": "delta",
                    "email": "delta@example.test",
                    "active": false,
                    "fileCount": 5,
                    "quota": {
                        "ok": false,
                        "authFailedEpoch": 1796184000,
                        "error": "401 Unauthorized"
                    }
                }
            ]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw, Some(Path::new("/home/dev")), None).unwrap();
    assert_eq!(snap.agy_accounts.auto_switch.load_balance_five_hour_gap_pct, 20);
    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/repo-alpha"),
        5,
    );
    for id in ["alpha", "beta", "gamma", "delta"] {
        app.revealed_accounts.insert(id.to_string());
    }

    // 1. Overview (`1 总览`): wide/medium expands running slot `beta` (池内·2进程), folds others
    // under `同池:`, shows `auto 负载均衡`, and never says `实盘` or `备用`.
    for (w, h) in [(160u16, 45u16), (120, 38)] {
        let ov = render_to_string(&mut app, w, h);
        assert_lines_fit_width(&ov, w as usize);
        assert!(
            ov.contains("auto 负载均衡"),
            "overview {w}x{h} must highlight auto 负载均衡:\n{ov}"
        );
        assert!(
            ov.contains("beta (beta@example.test) (池内·2进程)")
                || ov.contains("● beta (beta@example.test) (池内·2进程)"),
            "overview {w}x{h} should expand top running account beta:\n{ov}"
        );
        assert!(
            ov.contains("同池:") && ov.contains("gamma 75%·跑1"),
            "overview {w}x{h} should label folded accounts 同池: with running indicator:\n{ov}"
        );
        assert!(
            !ov.contains("实盘") && !ov.contains("备用"),
            "overview {w}x{h} in auto mode must not show 实盘/备用:\n{ov}"
        );
    }
    let ov80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&ov80, 80);
    assert!(
        ov80.contains("auto 负载均衡")
            && ov80.contains("● beta (beta@example.test) (池内·2进程)")
            && ov80.contains("· alpha (alpha@example.test) (池内)"),
        "narrow overview 80x24 should show auto 负载均衡 and per-account pool/running state:\n{ov80}"
    );
    assert!(
        !ov80.contains("★ alpha") && !ov80.contains("实盘") && !ov80.contains("备用"),
        "narrow overview 80x24 must not mark alpha as ★ active or say 实盘/备用:\n{ov80}"
    );

    // 2. Quota tab (`3 额度`): default `auto` row + list badges + detail pane across widths.
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    for (w, h) in [(160u16, 45u16), (120, 38)] {
        let q = render_to_string(&mut app, w, h);
        assert_lines_fit_width(&q, w as usize);
        assert!(q.contains("● 跑2"), "list {w}x{h} should show ● 跑2 for beta:\n{q}");
        assert!(q.contains("● 跑1"), "list {w}x{h} should show ● 跑1 for gamma:\n{q}");
        assert!(q.contains("池内"), "list {w}x{h} should show 池内 for idle healthy alpha:\n{q}");
        assert!(q.contains("⚠ 失效"), "list {w}x{h} should show ⚠ 失效 for delta:\n{q}");
        assert!(
            q.contains("委派层：auto 多号并发负载均衡（池内 3 个可用 · 当前并发 3：beta")
                && q.contains("gamma 1）"),
            "auto detail {w}x{h} missing mode/concurrency line:\n{q}"
        );
        if w >= 160 {
            assert!(
                q.contains("委派层：auto 多号并发负载均衡（池内 3 个可用 · 当前并发 3：beta 2, gamma 1）"),
                "auto detail {w}x{h} should fit full mode/concurrency line:\n{q}"
            );
        }
        assert!(
            q.contains("策略：优先绿档且在跑最少号；同并发绿档 5h 差≥20% 选余量更高号")
                && q.contains("粘原号"),
            "auto detail {w}x{h} missing policy line with parsed 20%:\n{q}"
        );
        if w >= 160 {
            assert!(
                q.contains("策略：优先绿档且在跑最少号；同并发绿档 5h 差≥20% 选余量更高号；续作粘原号"),
                "auto detail {w}x{h} should fit full policy line:\n{q}"
            );
        }
        assert!(
            q.contains("档位：绿 5h≥20% 且 7d≥10% · 写手预扣 5% · 刷新 ≥15m"),
            "auto detail {w}x{h} missing tier threshold line:\n{q}"
        );
        assert!(
            q.contains("Gemini：下次新会话 → alpha（绿档）"),
            "auto detail {w}x{h} missing pool prediction:\n{q}"
        );
        assert!(
            q.contains("主控层（~/.gemini）：未登录（独立于委派池；选中具体账号按 m 切换"),
            "auto detail {w}x{h} missing bottom host login note:\n{q}"
        );
        assert!(
            !q.contains("实盘")
                && !q.contains("当前指针")
                && !q.contains("手动 agy 默认号")
                && !q.contains("本机手动默认")
                && !q.contains("备用"),
            "quota {w}x{h} in auto mode must not show legacy jargon:\n{q}"
        );
    }

    // Narrow 80x24 auto detail & account detail checks.
    let q80_auto = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&q80_auto, 80);
    assert!(
        q80_auto.contains("auto 负载均衡") && q80_auto.contains("下次新会话"),
        "narrow 80x24 auto detail should explain load-balance & next pick:\n{q80_auto}"
    );
    assert!(
        !q80_auto.contains("实盘")
            && !q80_auto.contains("当前指针")
            && !q80_auto.contains("本机手动默认"),
        "narrow 80x24 auto detail must not show legacy jargon:\n{q80_auto}"
    );

    // Move selection to top (`alpha`, active=true, idle, not host login) -> shows both orthogonal layers cleanly.
    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
    let q_alpha_160 = render_to_string(&mut app, 160, 45);
    assert_lines_fit_width(&q_alpha_160, 160);
    assert!(
        q_alpha_160.contains("委派：auto 池内")
            && q_alpha_160.contains("主控：否（当前为 未登录，按 m 切为主控）")
            && !q_alpha_160.contains("本机手动默认")
            && !q_alpha_160.contains("实盘"),
        "alpha detail should show orthogonal delegation and host login layers:\n{q_alpha_160}"
    );
    let q_alpha_80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&q_alpha_80, 80);
    assert!(
        q_alpha_80.contains("· 池内")
            && q_alpha_80.contains("委派层：")
            && q_alpha_80.contains("主控层（~/.gemini）：")
            && !q_alpha_80.contains("实盘")
            && !q_alpha_80.contains("本机手动默认"),
        "narrow alpha detail should show · 池内 and two-layer labels:\n{q_alpha_80}"
    );

    // Move selection down to `beta` (running 2) -> narrow badge shows `● 在跑2`.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    let q_beta_80 = render_to_string(&mut app, 80, 24);
    assert_lines_fit_width(&q_beta_80, 80);
    assert!(
        q_beta_80.contains("● 在跑2") && !q_beta_80.contains("实盘") && !q_beta_80.contains("备用"),
        "narrow beta detail should show ● 在跑2:\n{q_beta_80}"
    );
}

#[test]
fn two_layer_live_slot_and_quota_keybindings_wide_and_narrow() {
    use delegate_tui::app::{AppAction, Overlay, ViewTab};
    use delegate_tui::data::parse_snapshot_json;

    // 1. Fixed delegation (`active: "alpha"`) while host login is `liveSlot: "danny"` (orthogonal!)
    //    plus 1 bare host agy process (`run` omitted) and 1 delegate overlay process (`run: "r-1"`).
    let raw_fixed = r#"{
        "generatedAt": "2026-12-03T01:00:00Z",
        "repos": [{"repo": "/home/dev/repo-alpha", "runs": []}],
        "agyAccounts": {
            "active": "alpha",
            "mode": "fixed",
            "selected": "alpha",
            "liveSlot": "danny",
            "liveEmail": "danny@example.test",
            "liveDrifted": false,
            "quotaAgeSeconds": 60,
            "runningAgy": [
                {"pid": 2001, "account": "alpha", "run": "r-1", "role": "write", "cmdline": "agy -p"},
                {"pid": 2002, "account": "danny", "cmdline": "/usr/local/bin/agy --agent lead"}
            ],
            "autoSwitch": {
                "enabled": false,
                "mode": "fixed",
                "fiveHourMinPct": 20,
                "weeklyMinPct": 10,
                "refreshMinutes": 15,
                "perRunReservePct": 5,
                "loadBalanceFiveHourGapPct": 15,
                "poolCurrent": {"gemini": "alpha", "claude_gpt": "alpha"},
                "poolSummary": {}
            },
            "rateShifts": [{
                "account": "alpha",
                "pool": "gemini",
                "poolLabel": "Gemini",
                "window": "weekly",
                "windowLabel": "周额度",
                "baselineRate": 3000000.0,
                "currentRate": 1500000.0,
                "ratio": 2.0,
                "acked": false
            }],
            "accounts": [
                {
                    "id": "alpha",
                    "email": "alpha@example.test",
                    "active": true,
                    "fileCount": 5,
                    "quota": {
                        "ok": true,
                        "ageSeconds": 30,
                        "entries": [
                            {"pool": "Gemini", "window": "fiveHour", "remainingPct": 85.0, "resetInSeconds": 10000},
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 80.0, "resetInSeconds": 300000}
                        ]
                    }
                },
                {
                    "id": "danny",
                    "email": "danny@example.test",
                    "active": false,
                    "fileCount": 5,
                    "quota": {
                        "ok": true,
                        "ageSeconds": 30,
                        "entries": [
                            {"pool": "Gemini", "window": "fiveHour", "remainingPct": 92.0, "resetInSeconds": 10000},
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 88.0, "resetInSeconds": 300000}
                        ]
                    }
                }
            ]
        },
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;

    let snap = parse_snapshot_json(raw_fixed, Some(Path::new("/home/dev")), None).unwrap();
    assert_eq!(snap.agy_accounts.live_slot.as_deref(), Some("danny"));
    assert_eq!(snap.agy_accounts.host_login_slot(), Some("danny"));
    assert!(snap.agy_accounts.is_host_login("danny"));
    assert!(!snap.agy_accounts.is_host_login("alpha"));
    assert_eq!(snap.agy_accounts.bare_running_agy_count(), 1);

    let mut app = App::new(
        snap,
        PathBuf::from("delegate"),
        PathBuf::from("/home/dev/repo-alpha"),
        5,
    );
    app.revealed_accounts.insert("alpha".to_string());
    app.revealed_accounts.insert("danny".to_string());

    // Overview wide + narrow: shows orthogonal delegation (`固定 alpha`) and host (`danny`), plus `danny [主控]`.
    for (w, h) in [(160u16, 45u16), (120, 38), (80, 24)] {
        let ov = render_to_string(&mut app, w, h);
        assert_lines_fit_width(&ov, w as usize);
        assert!(
            ov.contains("委派: 固定 alpha · 主控: danny"),
            "overview {w}x{h} missing two-layer title:\n{ov}"
        );
        assert!(
            ov.contains("danny [主控]") || ov.contains("danny (danny@example.test) [主控]"),
            "overview {w}x{h} missing [主控] badge on danny:\n{ov}"
        );
        assert!(
            !ov.contains("实盘")
                && !ov.contains("本机手动默认")
                && !ov.contains("手动 agy 默认号")
                && !ov.contains("备用"),
            "overview {w}x{h} must not contain legacy terms:\n{ov}"
        );
    }

    // Quota tab (`3 额度`): left title + rows + right details across widths.
    app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert_eq!(app.tab, ViewTab::Quota);
    for (w, h) in [(160u16, 45u16), (120, 38), (80, 24)] {
        let q = render_to_string(&mut app, w, h);
        assert_lines_fit_width(&q, w as usize);
        assert!(
            q.contains("账号与额度 · 委派:固定alpha · 主控:danny"),
            "quota {w}x{h} missing two-layer pane title:\n{q}"
        );
        assert!(q.contains("★ 固定"), "quota {w}x{h} missing ★ 固定:\n{q}");
        assert!(q.contains("闲置"), "quota {w}x{h} missing 闲置:\n{q}");
        assert!(q.contains("danny [主控]"), "quota {w}x{h} missing danny [主控]:\n{q}");
        assert!(
            q.contains("a 委派auto") || q.contains("a委派auto"),
            "quota {w}x{h} footer missing a 委派auto:\n{q}"
        );
        assert!(
            q.contains("u 委派固定") || q.contains("u委派固定"),
            "quota {w}x{h} footer missing u 委派固定:\n{q}"
        );
        assert!(
            q.contains("m 切主控") || q.contains("m切主控"),
            "quota {w}x{h} footer missing m 切主控:\n{q}"
        );
        assert!(
            q.contains("c 确认费率") || q.contains("c确认费率"),
            "quota {w}x{h} footer missing c 确认费率:\n{q}"
        );
        assert!(
            !q.contains("实盘")
                && !q.contains("本机手动默认")
                && !q.contains("手动 agy 默认号")
                && !q.contains("备用"),
            "quota {w}x{h} must not contain legacy terms:\n{q}"
        );
    }

    // Help modal lists updated quota keys.
    app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
    let help = render_to_string(&mut app, 120, 38);
    assert!(
        help.contains("a / u / m / c") && help.contains("委派auto / 委派固定 / 切主控登录 / 确认费率变化"),
        "help modal missing updated quota keys:\n{help}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Currently selected row is `alpha` (active=true, not host login).
    // 1) Pressing `a` from `alpha` row directly opens auto delegation confirm modal!
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    let auto_modal = render_to_string(&mut app, 130, 30);
    assert!(auto_modal.contains("确认切换委派账号（不影响主控）"), "{auto_modal}");
    assert!(auto_modal.contains("不影响当前主控登录 danny"), "{auto_modal}");
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::SwitchAgyAccount("auto".to_string())
    );
    app.switching_account = None;

    // 2) Pressing `c` on `alpha` confirms rate shift for `alpha`.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::AckQuotaRateShift(Some("alpha".to_string()))
    );

    // 3) Pressing `m` on `alpha` opens ConfirmHostLoginSwitch with bare agy warning!
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay,
        Overlay::ConfirmHostLoginSwitch {
            ref id,
            bare_running_count: 1,
            force_suggested: true,
            ..
        } if id == "alpha"
    ));
    let host_modal = render_to_string(&mut app, 130, 30);
    assert!(host_modal.contains("确认切换主控登录（~/.gemini）"), "{host_modal}");
    assert!(host_modal.contains("仅切换本机交互式 agy 主控账号（~/.gemini）"), "{host_modal}");
    assert!(host_modal.contains("当前有 1 个本机主控 agy 进程在跑"), "{host_modal}");
    assert!(
        host_modal.contains("Enter/y 预约下次启动生效")
            && host_modal.contains("f 立即强制切换(--force)")
            && host_modal.contains("下次启动 agy 自动切换至 alpha"),
        "{host_modal}"
    );
    // Confirming with `f` emits forced SwitchAgyHostLogin.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)),
        AppAction::SwitchAgyHostLogin {
            id: "alpha".to_string(),
            force: true,
        }
    );
    app.switching_account = None;

    // Reopen `m` and confirm with `y` -> normal (force: false) SwitchAgyHostLogin.
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::SwitchAgyHostLogin {
            id: "alpha".to_string(),
            force: false,
        }
    );
    app.switching_account = None;

    // 4) Move down to `danny` (already host login): `m` toasts instead of opening modal.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("danny 已是当前主控登录")
    );

    // 5) Move down to `auto` row: `m` rejects with clear toast.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("主控登录不支持 auto，请先选中具体账号再按 m")
    );
}

#[test]
fn pending_host_login_renders_badges_headers_details_and_no_bare_modal() {
    use delegate_tui::app::{AppAction, ViewTab};
    use delegate_tui::data::parse_snapshot_json;

    let raw = r#"{
        "schemaVersion": 1,
        "seq": 2,
        "generatedEpoch": 1796052900,
        "repos": [],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "agyAccounts": {
            "active": "danny",
            "liveSlot": "danny",
            "pendingHostLogin": "guimondbuchinsky",
            "liveEmail": "danny@example.test",
            "runningAgy": [],
            "accounts": [
                {
                    "id": "danny",
                    "email": "danny@example.test",
                    "active": true,
                    "quota": {
                        "ok": true,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 90.0}
                        ]
                    }
                },
                {
                    "id": "guimondbuchinsky",
                    "email": "gui@example.test",
                    "active": false,
                    "quota": {
                        "ok": true,
                        "ageSeconds": 60,
                        "entries": [
                            {"pool": "Gemini", "window": "weekly", "remainingPct": 80.0}
                        ]
                    }
                }
            ]
        }
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    assert_eq!(
        snap.agy_accounts.pending_host_login_slot(),
        Some("guimondbuchinsky")
    );
    assert!(snap.agy_accounts.is_pending_host_login("guimondbuchinsky"));
    assert!(!snap.agy_accounts.is_pending_host_login("danny"));

    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    app.revealed_accounts.insert("danny".to_string());
    app.revealed_accounts
        .insert("guimondbuchinsky".to_string());

    // Overview wide + narrow: shows `danny→待切guimondbuchinsky` and `[待切主控]`.
    app.tab = ViewTab::Overview;
    for (w, h) in [(160, 40), (80, 26)] {
        let ov = render_to_string(&mut app, w, h);
        assert!(
            ov.contains("主控: danny→待切guimondbuchinsky"),
            "overview {w}x{h} missing pending host title:\n{ov}"
        );
        assert!(
            ov.contains("[待切主控]"),
            "overview {w}x{h} missing [待切主控] badge:\n{ov}"
        );
    }

    // Quota wide: title has `主控:danny→待切guimondbuchinsky`, row has `[待切主控]`, detail has cancel hint.
    app.tab = ViewTab::Quota;
    app.selected_account = Some(1); // select `guimondbuchinsky`
    let q_wide = render_to_string(&mut app, 160, 36);
    assert!(
        q_wide.contains("主控:danny→待切guimondbuchinsky"),
        "quota wide missing pending title:\n{q_wide}"
    );
    assert!(
        q_wide.contains("[待切主控]"),
        "quota wide missing [待切主控] badge:\n{q_wide}"
    );
    assert!(
        q_wide.contains("已预约下次启动 agy 切换为 guimondbuchinsky（选当前主控按 m 可取消预约）"),
        "quota wide missing pending detail hint:\n{q_wide}"
    );

    // Pressing `m` on `guimondbuchinsky` with bare_running_count == 0 opens immediate-switch modal.
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    let modal = render_to_string(&mut app, 120, 28);
    assert!(
        modal.contains("Enter/y 立即切换 · Esc/n 取消"),
        "no-bare modal missing immediate hint:\n{modal}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Selecting `danny` (current host) and pressing `m` directly cancels pending switch.
    app.selected_account = Some(0);
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)),
        AppAction::SwitchAgyHostLogin {
            id: "danny".to_string(),
            force: false,
        }
    );
}
