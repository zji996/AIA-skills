use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "delegate-work-test-{tag}-{}-{}",
        std::process::id(),
        now_ns()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn owner_readme_scan_is_read_only_and_detects_open_resolved_rejected() {
    let repo = temp_dir("owner");
    let owner_dir = repo.join("docs/owner");
    fs::create_dir_all(&owner_dir).unwrap();
    let readme = owner_dir.join("README.md");
    let content = "# 所有者案头\n\
        \n\
        ## 要你动手\n\
        | 编号 | 做什么 |\n\
        | --- | --- |\n\
        | Q18 | 删掉两条记忆 |\n\
        \n\
        ## 方向\n\
        | 编号 | 说明 |\n\
        | --- | --- |\n\
        | [D002](directions/streaming-motion.md) | 流式驱动 |\n\
        \n\
        ## 已否\n\
        | 日期 | 编号 | 事项 |\n\
        | --- | --- | --- |\n\
        | 2026-11-23 | Q19 | 买直连 |\n\
        \n\
        ---\n\
        主控维护规则：编号（Q、D）只增不复用。\n";
    fs::write(&readme, content).unwrap();

    assert_eq!(check_owner_readme(&repo, "Q18"), OwnerStatus::Waiting);
    assert_eq!(check_owner_readme(&repo, "D002"), OwnerStatus::Waiting);
    assert_eq!(check_owner_readme(&repo, "Q19"), OwnerStatus::Rejected);
    assert_eq!(check_owner_readme(&repo, "Q17"), OwnerStatus::Resolved);
    // Verify file was never modified
    assert_eq!(fs::read_to_string(&readme).unwrap(), content);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn work_closed_cycle_detection() {
    let items = vec![
        WorkItem {
            id: "W001".into(),
            wait_on: vec!["work_closed:W002".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W002".into(),
            wait_on: vec!["work_closed:W003".into()],
            ..Default::default()
        },
    ];
    assert!(has_work_cycle(&items, "W003", &["work_closed:W001".into()]));
    assert!(has_work_cycle(&items, "W001", &["work_closed:W001".into()]));
    assert!(!has_work_cycle(&items, "W004", &["work_closed:W001".into()]));
}

#[test]
fn table_row_respects_100_char_budget_and_contains_6_columns() {
    let row = TableRow {
        id: "W019".into(),
        repo: "demo-app".into(),
        title: "3D 默认待机动作与默认书房场景上线以及很长很长的标题测试截断".into(),
        state: "ready".into(),
        focus: "上游 007d 已合入".into(),
        next: "start --work W019 --prompt-file .local/plan/brief-body-idle-scene.md".into(),
        is_ephemeral: false,
        run_id: String::new(),
        missing_class: false,
        is_claimed: false,
        is_owner_pending: false,
    };
    let rendered = format_table_row(&row);
    assert!(rendered.chars().count() <= 100, "row too long: {rendered}");
    assert!(rendered.contains("[W019]"));
    assert!(rendered.contains("[demo-app]"));
    assert!(rendered.contains("ready"));
    assert!(rendered.contains("下一步："));
}

#[test]
fn time_spec_parses_durations_dates_and_iso() {
    let base = iso_epoch("2026-11-23T00:00:00Z").unwrap();
    assert_eq!(
        parse_time_spec("4h", base).unwrap(),
        "2026-11-23T04:00:00Z"
    );
    assert_eq!(
        parse_time_spec("2026-11-30", base).unwrap(),
        "2026-11-30T00:00:00Z"
    );
    assert_eq!(
        parse_time_spec("2026-11-30T12:30:00Z", base).unwrap(),
        "2026-11-30T12:30:00Z"
    );
    assert!(parse_time_spec("not-a-time", base).is_err());
}

#[test]
fn import_md_parses_sections_refs_dates_and_briefs() {
    let dir = temp_dir("import");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let md = dir.join("backlog.md");
    fs::write(
        &md,
        "# 待办\n\
         ## 等前置条件\n\
         - 3D 顶层空间（007d 链）合入后：派 .local/plan/brief-body-idle-scene.md\n\
         ## 主控自己做\n\
         - 观察影子：2099-11-30 或 12-31 跑报告\n\
         ## 可派（排队）\n\
         - 清理旧兼容列\n\
         ## 要所有者定\n\
         - D002：身体第二步是否改流式驱动\n",
    )
    .unwrap();

    let drafts = parse_markdown_backlog(&md, &state, None, &[]).unwrap();
    assert_eq!(drafts.len(), 4);
    assert_eq!(drafts[0].state, "blocked");
    assert!(drafts[0].wait_on.contains(&"run_applied:007d".to_string()));
    assert_eq!(drafts[0].brief, ".local/plan/brief-body-idle-scene.md");
    assert_eq!(drafts[2].state, "ready");
    assert_eq!(drafts[3].owner_ref, "D002");
    assert!(drafts[3].wait_on.contains(&"owner:D002".to_string()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn import_md_supports_h3_ordered_lists_and_task_checkboxes() {
    let dir = temp_dir("import-prose");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let md = dir.join("backlog.md");
    fs::write(
        &md,
        "# 待办\n\
         ## 暂缓\n\
         ### 界面微调\n\
         1. 调整按钮间距\n\
         2) 统一图标尺寸\n\
         ### 清单任务\n\
         - [ ] 补齐重试日志\n\
         - [x] 已完成的旧任务（应跳过）\n\
         - [X] 另一个已完成任务（应跳过）\n\
         1. [ ] 有序未完成任务\n\
         2. [x] 有序已完成任务（应跳过）\n\
         - [x86] 支持 x86 目标检测\n\
         ```markdown\n\
         - 代码块里的示例行不应导入\n\
         ```\n",
    )
    .unwrap();

    let drafts = parse_markdown_backlog(&md, &state, None, &[]).unwrap();
    let titles: Vec<&str> = drafts.iter().map(|d| d.title.as_str()).collect();
    assert_eq!(
        titles,
        vec![
            "调整按钮间距",
            "统一图标尺寸",
            "补齐重试日志",
            "有序未完成任务",
            "[x86] 支持 x86 目标检测",
        ],
        "{drafts:?}"
    );
    // Inherits `暂缓` from parent `## 暂缓` under `### 界面微调`.
    assert_eq!(drafts[0].section, "暂缓 / 界面微调");
    assert_eq!(drafts[0].state, "deferred");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_legacy_notes_and_deferred_is_idempotent() {
    let dir = temp_dir("migrate");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    fs::create_dir_all(repo.join(".local/delegate")).unwrap();

    // Register repo
    notes::register_repo_paths(&state, &repo, &runs_dir);

    // Write legacy notes.json
    write_json(
        runs_dir.join("notes.json"),
        &json!({
            "chains": [{
                "root": "20261122-100000-r1",
                "runs": ["20261122-100000-r1"],
                "name": "旧待办任务",
                "latestRun": "20261122-100000-r1",
                "cleaned": true,
                "applied": true,
                "items": [{
                    "text": "核对线上日志",
                    "createdAt": "2026-11-22T02:00:00Z",
                    "done": false
                }]
            }]
        }),
    )
    .unwrap();

    // Write legacy deferred.tsv (fresh)
    let now_s = epoch() as i64;
    fs::write(
        repo.join(".local/delegate/deferred.tsv"),
        format!("20261123-100000-r2\t等发布窗口\t{now_s}\n"),
    )
    .unwrap();

    let mut items = Vec::new();
    assert!(migrate_legacy_locked(&state, &mut items));
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|w| w.state == "verify" && w.title == "旧待办任务" && w.pending_followups() == 1));
    assert!(items.iter().any(|w| w.state == "deferred" && w.defer_reason == "等发布窗口"));

    // Second pass is idempotent (no duplicates!)
    assert!(!migrate_legacy_locked(&state, &mut items));
    assert_eq!(items.len(), 2);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn owner_work_item_roundtrip_id_normalization_and_unlock_on_close() {
    assert_eq!(normalize_work_id("w5").as_deref(), Some("W005"));
    assert_eq!(normalize_work_id("q7").as_deref(), Some("Q07"));
    assert_eq!(normalize_work_id("Q18").as_deref(), Some("Q18"));
    assert_eq!(normalize_work_id("d2").as_deref(), Some("D002"));
    assert_eq!(normalize_work_id("D002").as_deref(), Some("D002"));
    assert_eq!(normalize_work_id("X1"), None);

    let dir = temp_dir("owner-work");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let owner_item = WorkItem {
        id: "Q20".into(),
        title: "是否切到流式动作".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "attention".into(),
        brief: "docs/owner/directions/streaming.md".into(),
        owner: Some(OwnerInfo {
            kind: "card".into(),
            ask: "身体第二步是否改成流式驱动？".into(),
            recommendation: "建议先跑 2 天验证再决定".into(),
            if_undecided: "沿用固定片段".into(),
            cost: "2 天开发".into(),
            ..Default::default()
        }),
        created_at: "2026-11-23T08:00:00Z".into(),
        updated_at: "2026-11-23T08:00:00Z".into(),
        state_since: "2026-11-23T08:00:00Z".into(),
        ..Default::default()
    };
    let waiting_item = WorkItem {
        id: "W001".into(),
        title: "实施流式动作".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "blocked".into(),
        wait_on: vec!["owner:Q20".into()],
        owner_ref: "Q20".into(),
        created_at: "2026-11-23T08:01:00Z".into(),
        updated_at: "2026-11-23T08:01:00Z".into(),
        state_since: "2026-11-23T08:01:00Z".into(),
        ..Default::default()
    };
    save_raw(&state, &[owner_item, waiting_item]).unwrap();

    // Roundtrip JSON + waitOnStatus in load_readonly_json
    let snap = load_readonly_json(&state);
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0]["owner"]["kind"], "card");
    assert_eq!(snap[0]["owner"]["ifUndecided"], "沿用固定片段");
    assert_eq!(snap[1]["state"], "blocked");
    assert_eq!(snap[1]["waitOnStatus"][0]["satisfied"], false);
    assert!(snap[1]["waitOnStatus"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("等所有者 Q20"));

    // Dropping Q20 must NOT auto-unlock W001
    let mut items = load_raw(&state);
    items[0].state = "done".into();
    items[0].closed_kind = "dropped".into();
    items[0].close_reason = "先不做".into();
    reconcile_all_locked(&state, &mut items);
    assert_eq!(items[1].state, "blocked");

    // Closing Q20 with evidence unlocks W001 to ready automatically
    items[0].closed_kind = "closed".into();
    items[0].close_evidence = "所有者：同意".into();
    let rec = reconcile_all_locked(&state, &mut items);
    assert_eq!(items[1].state, "ready");
    assert_eq!(rec.unlocked_ready.len(), 1);
    assert_eq!(rec.unlocked_ready[0].id, "W001");

    // Next owner ID allocation respects existing Q/D items
    assert_eq!(next_owner_id(&items, "nod"), "Q21");
    assert_eq!(next_owner_id(&items, "direction"), "D001");

    // Render card includes owner details
    let card = render_card(&items[0], &items, &state, epoch() as i64);
    assert!(card.contains("所有者事项：看卡（card）"), "{card}");
    assert!(card.contains("主控建议：建议先跑 2 天验证再决定"), "{card}");
    assert!(card.contains("不定会怎样：沿用固定片段"), "{card}");
    assert!(card.contains("成本：2 天开发"), "{card}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn w044_cleaned_and_zero_change_runs_do_not_force_attention() {
    let dir = temp_dir("w044");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    notes::register_repo_paths(&state, &repo, &runs_dir);

    // 1) W038-like item: structured wait_on + a live zero-change delivered write run
    let r0 = runs_dir.join("20261123-100000-zero");
    fs::create_dir_all(&r0).unwrap();
    write_json(
        r0.join("meta.json"),
        &json!({"run": "20261123-100000-zero", "name": "zero", "mode": "write", "workId": "W038"}),
    )
    .unwrap();
    write_json(
        r0.join("summary.json"),
        &json!({
            "state": "delivered",
            "changes": {"files": 0, "added": 0, "deleted": 0},
            "pendingChanges": {"files": 0, "added": 0, "deleted": 0}
        }),
    )
    .unwrap();
    fs::write(r0.join("exit_code"), "0\n").unwrap();

    let mut w038 = WorkItem {
        id: "W038".into(),
        title: "Phase 0 收尾".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(), // simulate stale attention from pre-6.36
        wait_on: vec!["after_time:2099-01-01T00:00:00Z".into()],
        created_at: "2026-11-23T08:00:00Z".into(),
        updated_at: "2026-11-23T08:00:00Z".into(),
        state_since: "2026-11-23T08:00:00Z".into(),
        ..Default::default()
    };
    w038.add_run("20261123-100000-zero", Some(&r0), Some(&repo.to_string_lossy()));

    // 2) Live zero-change delivered write run WITHOUT wait_on -> verify + focus "已收取"
    let r1 = runs_dir.join("20261123-100500-zero2");
    fs::create_dir_all(&r1).unwrap();
    write_json(
        r1.join("meta.json"),
        &json!({"run": "20261123-100500-zero2", "name": "zero2", "mode": "write", "workId": "W039"}),
    )
    .unwrap();
    write_json(
        r1.join("summary.json"),
        &json!({
            "state": "delivered",
            "changes": {"files": 0, "added": 0, "deleted": 0},
            "pendingChanges": {"files": 0, "added": 0, "deleted": 0}
        }),
    )
    .unwrap();
    fs::write(r1.join("exit_code"), "0\n").unwrap();

    let mut w039 = WorkItem {
        id: "W039".into(),
        title: "零改动确认".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "active".into(),
        created_at: "2026-11-23T08:05:00Z".into(),
        updated_at: "2026-11-23T08:05:00Z".into(),
        state_since: "2026-11-23T08:05:00Z".into(),
        ..Default::default()
    };
    w039.add_run("20261123-100500-zero2", Some(&r1), Some(&repo.to_string_lossy()));

    // 3) Archived/cleaned run directory (under archive/<run>/record) must be ignored completely!
    let arch_rec = dir.join("archive/20261123-090000-old/record");
    fs::create_dir_all(&arch_rec).unwrap();
    write_json(
        arch_rec.join("meta.json"),
        &json!({"run": "20261123-090000-old", "name": "old", "mode": "write", "workId": "W040"}),
    )
    .unwrap();
    write_json(
        arch_rec.join("summary.json"),
        &json!({
            "state": "delivered",
            "changes": {"files": 2, "added": 10, "deleted": 1},
            "pendingChanges": {"files": 2, "added": 10, "deleted": 1}
        }),
    )
    .unwrap();
    fs::write(arch_rec.join("exit_code"), "0\n").unwrap();

    let mut w040 = WorkItem {
        id: "W040".into(),
        title: "已归档项".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(),
        wait_on: vec!["after_time:2099-01-01T00:00:00Z".into()],
        cleaned: true,
        created_at: "2026-11-23T07:00:00Z".into(),
        updated_at: "2026-11-23T07:00:00Z".into(),
        state_since: "2026-11-23T07:00:00Z".into(),
        ..Default::default()
    };
    w040.add_run("20261123-090000-old", Some(&arch_rec), Some(&repo.to_string_lossy()));

    let mut items = vec![w038, w039, w040];
    let now_epoch = epoch() as i64;
    reconcile_all_locked(&state, &mut items);

    assert_eq!(items[0].state, "blocked", "W038 must honor wait_on, not attention");
    let w38_focus = focus_for_item(&items[0], &items, &state, now_epoch);
    assert!(
        w38_focus.starts_with("等到 ") && w38_focus.contains("01-01"),
        "expected local short date in focus, got: {w38_focus}"
    );

    assert_eq!(items[1].state, "verify", "live zero-change delivery should move to verify");
    assert_eq!(focus_for_item(&items[1], &items, &state, now_epoch), "已收取");

    assert_eq!(items[2].state, "blocked", "cleaned/archived run must not affect work state");

    // Also check ephemeral zero-change run shows verify + 已收取
    let r_eph = runs_dir.join("20261123-101000-ephzero");
    fs::create_dir_all(&r_eph).unwrap();
    write_json(
        r_eph.join("meta.json"),
        &json!({"run": "20261123-101000-ephzero", "name": "ephzero", "mode": "write"}),
    )
    .unwrap();
    write_json(
        r_eph.join("summary.json"),
        &json!({
            "state": "delivered",
            "changes": {"files": 0, "added": 0, "deleted": 0},
            "pendingChanges": {"files": 0, "added": 0, "deleted": 0}
        }),
    )
    .unwrap();
    fs::write(r_eph.join("exit_code"), "0\n").unwrap();

    let eph_rows = ephemeral_run_rows(&items, &state, now_epoch);
    let zrow = eph_rows
        .iter()
        .find(|r| r.run_id == "20261123-101000-ephzero")
        .expect("ephemeral zero-change run row");
    assert_eq!(zrow.state, "verify");
    assert_eq!(zrow.focus, "已收取");
    assert!(!zrow.next.starts_with("apply"), "unexpected next: {}", zrow.next);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stale_thresholds_4h_verify_8h_ready_and_6h_cooldown() {
    let dir = temp_dir("stale-thresholds");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now_ep = epoch() as i64;
    let ago = |h: i64| format_epoch(now_ep - h * 3600 - 60, false, "%Y-%m-%dT%H:%M:%SZ");

    let mut items = vec![
        WorkItem {
            id: "W001".into(),
            title: "fresh verify 3h".into(),
            state: "verify".into(),
            state_since: format_epoch(now_ep - 3 * 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
            ..Default::default()
        },
        WorkItem {
            id: "W002".into(),
            title: "stale verify 4h".into(),
            state: "verify".into(),
            state_since: ago(4),
            ..Default::default()
        },
        WorkItem {
            id: "W003".into(),
            title: "fresh ready 7h".into(),
            state: "ready".into(),
            brief: "docs/b.md".into(),
            state_since: format_epoch(now_ep - 7 * 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
            ..Default::default()
        },
        WorkItem {
            id: "W004".into(),
            title: "stale ready 8h".into(),
            state: "ready".into(),
            brief: "docs/b.md".into(),
            state_since: ago(8),
            ..Default::default()
        },
        WorkItem {
            id: "W005".into(),
            title: "stale ready cooled 5h".into(),
            state: "ready".into(),
            brief: "docs/b.md".into(),
            state_since: ago(12),
            last_reminded_at: format_epoch(now_ep - 5 * 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
            ..Default::default()
        },
        WorkItem {
            id: "W006".into(),
            title: "stale ready cooldown expired 6h".into(),
            state: "ready".into(),
            brief: "docs/b.md".into(),
            state_since: ago(12),
            last_reminded_at: ago(6),
            ..Default::default()
        },
    ];

    let rec = reconcile_all_locked(&state, &mut items);
    let stale_ids: Vec<&str> = rec.stale_items.iter().map(|(w, _)| w.id.as_str()).collect();
    assert_eq!(stale_ids, vec!["W002", "W004", "W006"]);

    // Immediate second reconcile must respect 6h cooldown and emit nothing.
    let rec2 = reconcile_all_locked(&state, &mut items);
    assert!(rec2.stale_items.is_empty(), "{:?}", rec2.stale_items);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verify_on_auto_closes_with_evidence_supports_commit_exists_and_rejects_cmd() {
    assert!(normalize_verify_condition("cmd:true").is_err());
    assert!(normalize_verify_condition("manual:wait").is_err());
    assert_eq!(
        normalize_verify_condition("commit_exists:ABCDEF1").unwrap(),
        "commit_exists:abcdef1"
    );
    assert_eq!(
        normalize_verify_condition("work_closed:w1").unwrap(),
        "work_closed:W001"
    );
    assert_eq!(
        normalize_verify_condition("owner:q2").unwrap(),
        "owner:Q02"
    );

    let dir = temp_dir("verify-on");
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // Create a real git repo with one commit to test commit_exists:<sha>
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "init"]);
    let sha_out = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let full_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
    let short_sha = &full_sha[..7];

    assert!(commit_exists_in_repo(&repo, &full_sha));
    assert!(commit_exists_in_repo(&repo, short_sha));
    assert!(!commit_exists_in_repo(&repo, "deadbeef"));

    let now_iso = iso();
    let mut items = vec![
        WorkItem {
            id: "Q01".into(),
            title: "点头发布".into(),
            repo: repo.to_string_lossy().into_owned(),
            state: "attention".into(),
            owner: Some(OwnerInfo {
                kind: "nod".into(),
                ask: "点头发布".into(),
                ..Default::default()
            }),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            state_since: now_iso.clone(),
            ..Default::default()
        },
        WorkItem {
            id: "W001".into(),
            title: "带 verify_on 闭环".into(),
            repo: repo.to_string_lossy().into_owned(),
            state: "verify".into(),
            verify_on: vec![
                format!("commit_exists:{short_sha}"),
                "owner:Q01".into(),
            ],
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            state_since: now_iso.clone(),
            ..Default::default()
        },
        WorkItem {
            id: "W002".into(),
            title: "无 verify_on 的 verify 项".into(),
            repo: repo.to_string_lossy().into_owned(),
            state: "verify".into(),
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
            state_since: now_iso.clone(),
            ..Default::default()
        },
    ];

    // Q01 still open -> W001 stays verify; W002 has empty verify_on -> stays verify.
    reconcile_all_locked(&state, &mut items);
    assert_eq!(items[1].state, "verify");
    assert_eq!(items[2].state, "verify");

    // Close Q01 -> W001 auto-closes with evidence containing both condition results; W002 stays verify!
    items[0].state = "done".into();
    items[0].closed_kind = "closed".into();
    items[0].close_evidence = "所有者已点头".into();
    reconcile_all_locked(&state, &mut items);
    assert_eq!(items[1].state, "done");
    assert_eq!(items[1].closed_kind, "auto");
    assert!(
        items[1].close_evidence.contains(&format!("commit_exists:{short_sha}"))
            && items[1].close_evidence.contains("owner:Q01"),
        "evidence: {}",
        items[1].close_evidence
    );
    assert_eq!(items[2].state, "verify");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn owner_wait_keywords_and_repeated_defer_display() {
    assert!(matches_owner_wait_keyword("需要真机验证", ""));
    assert!(matches_owner_wait_keyword("普通改动", "对外发布前确认"));
    assert!(matches_owner_wait_keyword("删除旧表", ""));
    assert!(!matches_owner_wait_keyword("修单测", "cargo test 通过"));

    let dir = temp_dir("repeat-defer");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now_ep = epoch() as i64;

    let mut w = WorkItem {
        id: "W009".into(),
        title: "老被推迟的项".into(),
        state: "deferred".into(),
        defer_reason: "等窗口".into(),
        defer_until: "2026-11-26T00:00:00Z".into(),
        defer_streak: 2,
        ..Default::default()
    };
    assert!(!focus_for_item(&w, std::slice::from_ref(&w), &state, now_ep).contains("反复暂缓"));
    w.defer_streak = 3;
    assert!(focus_for_item(&w, std::slice::from_ref(&w), &state, now_ep).contains("反复暂缓"));
    let card = render_card(&w, std::slice::from_ref(&w), &state, now_ep);
    assert!(card.contains("反复暂缓（连续 3 次）"), "{card}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_under_state_lock_never_runs_git_even_without_final_entries() {
    let dir = temp_dir("reconcile-no-git-under-lock");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    let run_dir = runs_dir.join("20261124-120000-r1");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&run_dir).unwrap();

    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    fs::write(repo.join("a.txt"), "base\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "base"]);
    let base_tree = git_text(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap();

    fs::write(repo.join("a.txt"), "changed\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "after"]);
    let after_tree = git_text(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap();

    // Register repo in state/repos.json so `find_live_run_dir` resolves `20261124-120000-r1`.
    let runs_key = fs::canonicalize(&runs_dir).unwrap().to_string_lossy().into_owned();
    let repo_key = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();
    write_json(
        state.join("repos.json"),
        &json!({"repos": {runs_key.clone(): {"repo": repo_key.clone(), "runs": runs_key}}}),
    )
    .unwrap();

    // Legacy run record WITHOUT `finalEntries` in `changes.json`: calling `recorded_entries`
    // inside `.state.lock` previously invoked `git` and panicked in debug builds / printed
    // `forbidden slow operation (git/subprocess)` in release builds.
    write_json(
        run_dir.join("meta.json"),
        &json!({
            "run": "20261124-120000-r1",
            "mode": "write",
            "worktree": {"source": repo_key, "path": repo_key},
            "base": {"tree": base_tree}
        }),
    )
    .unwrap();
    write_json(
        run_dir.join("changes.json"),
        &json!({
            "top": repo_key,
            "base": base_tree,
            "after": after_tree,
            "changes": [{"path": "a.txt", "status": "M"}]
        }),
    )
    .unwrap();
    fs::write(run_dir.join("exit_code"), "0\n").unwrap();

    let now_iso = iso();
    let mut items = vec![WorkItem {
        id: "W001".into(),
        title: "downstream".into(),
        repo: repo_key,
        state: "blocked".into(),
        wait_on: vec!["run_applied:20261124-120000-r1".into()],
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso,
        ..Default::default()
    }];

    // 1. Prefetch outside state lock, then reconcile inside state lock: must NOT panic and MUST unlock W001.
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(rec.changed);
        assert_eq!(items[0].state, "ready");
    }

    // 2. Defense-in-depth: even without prefetch, calling reconcile under `.state.lock` must NOT panic.
    items[0].state = "blocked".into();
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let _ = reconcile_all_locked(&state, &mut items);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_legacy_manual_wait_strips_appends_followup_and_emits_event() {
    let dir = temp_dir("migrate-manual-wait");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let legacy_items = vec![
        WorkItem {
            id: "W001".into(),
            title: "仅手动前置项".into(),
            repo: "/tmp/demo".into(),
            state: "blocked".into(),
            wait_on: vec!["manual:等发版窗口\n第二行".into()],
            created_at: "2026-11-20T08:00:00Z".into(),
            updated_at: "2026-11-20T08:00:00Z".into(),
            state_since: "2026-11-20T08:00:00Z".into(),
            ..Default::default()
        },
        WorkItem {
            id: "W002".into(),
            title: "混合前置项".into(),
            repo: "/tmp/demo".into(),
            state: "blocked".into(),
            wait_on: vec![
                "manual:等接口上线".into(),
                "after_time:2099-01-01T00:00:00Z".into(),
            ],
            created_at: "2026-11-20T08:00:00Z".into(),
            updated_at: "2026-11-20T08:00:00Z".into(),
            state_since: "2026-11-20T08:00:00Z".into(),
            ..Default::default()
        },
    ];
    save_raw(&state, &legacy_items).unwrap();

    // First read rewrites work.jsonl once and emits one `work_migrated` event.
    let migrated = load_raw(&state);
    assert_eq!(migrated.len(), 2);
    assert!(migrated[0].wait_on.is_empty());
    assert_eq!(migrated[0].state, "ready");
    assert_eq!(migrated[0].followups.len(), 1);
    assert_eq!(migrated[0].followups[0].text, "原手动前置：等发版窗口 第二行");
    assert!(!migrated[0].followups[0].text.contains('\n'));

    assert_eq!(migrated[1].wait_on, vec!["after_time:2099-01-01T00:00:00Z"]);
    assert_eq!(migrated[1].state, "blocked");
    assert_eq!(migrated[1].followups.len(), 1);
    assert_eq!(migrated[1].followups[0].text, "原手动前置：等接口上线");

    // On-disk work.jsonl has no manual: left.
    let disk_text = fs::read_to_string(work_path(&state)).unwrap();
    assert!(!disk_text.contains("manual:"), "{disk_text}");
    assert!(disk_text.contains("原手动前置：等发版窗口 第二行"), "{disk_text}");

    let ev_lines: Vec<Value> = fs::read_to_string(state.join("events.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(ev_lines.len(), 1, "{ev_lines:?}");
    assert_eq!(ev_lines[0]["kind"], "work_migrated");
    assert_eq!(ev_lines[0]["payload"]["reason"], "manual_wait_removed");
    assert_eq!(ev_lines[0]["payload"]["workIds"], json!(["W001", "W002"]));

    // Second read is idempotent: no duplicate followup and no second event.
    let again = load_raw(&state);
    assert_eq!(again[0].followups.len(), 1);
    let ev_lines2: Vec<String> = fs::read_to_string(state.join("events.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(ev_lines2.len(), 1);

    // After migration, code no longer recognizes `manual:` in evaluate_condition.
    let ev = evaluate_condition("manual:legacy", &again[0], &again, &state, epoch() as i64);
    assert!(ev.detail.starts_with("未知前置："), "{}", ev.detail);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn validate_owner_fields_rejects_missing_and_title_copy() {
    let err = validate_owner_fields(None, Some("建议 A"), None, Some("1 天"), Some("发布审批"))
        .err()
        .expect("must reject missing fields");
    assert!(err.contains("--ask"), "{err}");
    assert!(err.contains("--if-undecided"), "{err}");
    assert!(!err.contains("--recommendation"), "{err}");
    assert!(!err.contains("--cost"), "{err}");

    let same_err = validate_owner_fields(
        Some("发布审批"),
        Some("建议 A"),
        Some("延期"),
        Some("1 天"),
        Some("发布审批"),
    )
    .err()
    .expect("must reject ask == title");
    assert!(same_err.contains("不能直接等于标题"), "{same_err}");

    let ok = validate_owner_fields(
        Some("是否批准对外发布？"),
        Some("建议批准"),
        Some("顺延至下周"),
        Some("零成本"),
        Some("发布审批"),
    )
    .expect("valid fields");
    assert_eq!(ok.ask, "是否批准对外发布？");
    assert_eq!(ok.recommendation, "建议批准");
    assert_eq!(ok.if_undecided, "顺延至下周");
    assert_eq!(ok.cost, "零成本");
}

#[test]
fn render_card_owner_snapshot_shows_waiting_work_items() {
    let dir = temp_dir("owner-card-snapshot");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let q10 = WorkItem {
        id: "Q10".into(),
        title: "路由方案选型".into(),
        repo: "/tmp/demo-app".into(),
        state: "attention".into(),
        owner: Some(OwnerInfo {
            kind: "nod".into(),
            ask: "是否采用方案 A 切换路由？".into(),
            recommendation: "建议选方案 A，回滚成本低".into(),
            if_undecided: "继续使用旧路由".into(),
            cost: "半天开发".into(),
            ..Default::default()
        }),
        created_at: "2026-11-24T10:00:00Z".into(),
        updated_at: "2026-11-24T10:00:00Z".into(),
        state_since: "2026-11-24T10:00:00Z".into(),
        ..Default::default()
    };
    let w1 = WorkItem {
        id: "W001".into(),
        title: "接入新路由".into(),
        repo: "/tmp/demo-app".into(),
        state: "blocked".into(),
        done_when: "全量单测与灰度通过".into(),
        brief: "docs/plan/routing-a.md".into(),
        wait_on: vec!["owner:Q10".into()],
        ..Default::default()
    };
    let w2 = WorkItem {
        id: "W002".into(),
        title: "清理旧路由配置".into(),
        repo: "/tmp/demo-app".into(),
        state: "blocked".into(),
        done_when: "删除旧配置并跑通冒烟".into(),
        wait_on: vec!["owner:q10".into()],
        ..Default::default()
    };
    let w3_done = WorkItem {
        id: "W003".into(),
        title: "已关闭旧项".into(),
        repo: "/tmp/demo-app".into(),
        state: "done".into(),
        wait_on: vec!["owner:Q10".into()],
        ..Default::default()
    };
    let all = vec![q10.clone(), w1, w2, w3_done];
    let now_ep = parse_iso_or_date_epoch("2026-11-24T12:00:00Z").unwrap();
    let card = render_card(&q10, &all, &state, now_ep);
    let expected = "\
[Q10] 路由方案选型 · [demo-app] · 状态：attention（已停留 2h）
所有者事项：点头（nod）
要你回答：是否采用方案 A 切换路由？
主控建议：建议选方案 A，回滚成本低
不定会怎样：继续使用旧路由
成本：半天开发
在等它的工作：
  - [W001] 接入新路由 · 完成条件：全量单测与灰度通过 · 说明：docs/plan/routing-a.md
  - [W002] 清理旧路由配置 · 完成条件：删除旧配置并跑通冒烟
闭环：delegate work close Q10 --evidence \"所有者：…\"（否决：delegate work drop Q10 --reason \"…\"）";
    assert_eq!(card, expected);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn has_open_closure_ignores_text_done_when_and_honors_structural_blockers() {
    let mut w = WorkItem {
        id: "W054".into(),
        title: "修复合入关项".into(),
        done_when: "单测全绿并通过人工检查".into(),
        ..Default::default()
    };
    assert!(!w.has_open_closure());

    w.needs_verify = true;
    assert!(w.has_open_closure());
    w.needs_verify = false;

    w.verify_on.push("owner:Q01".into());
    assert!(w.has_open_closure());
    w.verify_on.clear();

    w.artifacts.push(ArtifactItem {
        path: ".local/out.png".into(),
        source_run: String::new(),
        added_at: String::new(),
        note: String::new(),
    });
    assert!(w.has_open_closure());
    w.artifacts.clear();

    w.followups.push(FollowupItem {
        id: 1,
        kind: "note".into(),
        text: "补单测".into(),
        anchor: String::new(),
        source_run: String::new(),
        done: false,
        created_at: String::new(),
        done_at: None,
    });
    assert!(w.has_open_closure());
    w.followups[0].done = true;
    assert!(!w.has_open_closure());
}

#[test]
fn work_applied_eval_and_cycle_detection() {
    let dir = temp_dir("work-applied-eval");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now_ep = epoch() as i64;

    let mut items = vec![
        WorkItem {
            id: "W071".into(),
            title: "核心代码".into(),
            state: "verify".into(),
            needs_verify: true,
            applied: false,
            ..Default::default()
        },
        WorkItem {
            id: "W064".into(),
            title: "真机实测".into(),
            state: "blocked".into(),
            wait_on: vec!["work_applied:W071".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W072".into(),
            title: "已放弃上游".into(),
            state: "done".into(),
            closed_kind: "dropped".into(),
            applied: false,
            ..Default::default()
        },
        WorkItem {
            id: "W073".into(),
            title: "等已放弃上游".into(),
            state: "blocked".into(),
            wait_on: vec!["work_applied:W072".into()],
            ..Default::default()
        },
    ];

    assert!(!evaluate_condition("work_applied:W071", &items[1], &items, &state, now_ep).satisfied);
    // Applied while still in `verify` immediately satisfies `work_applied:W071`
    items[0].applied = true;
    assert!(evaluate_condition("work_applied:W071", &items[1], &items, &state, now_ep).satisfied);
    // Dropped upstream never auto-unlocks `work_applied:`
    assert!(!evaluate_condition("work_applied:W072", &items[3], &items, &state, now_ep).satisfied);

    // Cycle detection covers work_applied: and mixed work_applied:/work_closed: cycles
    assert!(has_work_cycle(&items, "W071", &["work_applied:W064".into()]));
    assert!(has_work_cycle(&items, "W071", &["work_closed:W064".into()]));
    assert!(!has_work_cycle(&items, "W099", &["work_applied:W064".into()]));

    // `--after-applied <Wxx>` parses to `work_applied:<Wxxx>` while run refs stay `run_applied:`
    let parsed = parse_wait_conditions(
        &[
            "--after-applied".into(),
            "w71,20261124-140427-delegate-fixes".into(),
            "--needs-verify".into(),
        ],
        false,
    )
    .unwrap();
    assert_eq!(
        parsed.wf.wait_on,
        vec![
            "work_applied:W071".to_string(),
            "run_applied:20261124-140427-delegate-fixes".to_string()
        ]
    );
    assert_eq!(parsed.wf.needs_verify, Some(true));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn blocked_downstream_walks_parent_chain_and_transitive_work_graph() {
    let items = vec![
        WorkItem {
            id: "W057".into(),
            title: "等根 run".into(),
            state: "blocked".into(),
            wait_on: vec!["run_applied:20261124-140427-delegate-fixes".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W058".into(),
            title: "等 W057 合入".into(),
            state: "blocked".into(),
            wait_on: vec!["work_applied:W057".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W069".into(),
            title: "等 W058 关闭".into(),
            state: "blocked".into(),
            wait_on: vec!["work_closed:W058".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W070".into(),
            title: "也等 W058".into(),
            state: "blocked".into(),
            wait_on: vec!["work_closed:W058".into()],
            ..Default::default()
        },
        WorkItem {
            id: "W071".into(),
            title: "已完成不计入".into(),
            state: "done".into(),
            wait_on: vec!["work_closed:W058".into()],
            ..Default::default()
        },
    ];

    // Leaf `bb52` carries its parent chain back to root `140427`
    let chain_ids = vec![
        "20261124-145101-bb52".to_string(),
        "20261124-140427-delegate-fixes".to_string(),
    ];
    let blocked = blocked_downstream_in(&items, &chain_ids, &[]);
    assert_eq!(blocked, vec!["W057", "W058", "W069", "W070"]);
}

#[test]
fn import_dag_rejects_dup_cycle_missing_brief_and_accepts_valid() {
    let dir = temp_dir("import-dag");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let brief_a = repo.join("brief-a.md");
    let brief_b = repo.join("brief-b.md");
    fs::write(&brief_a, "implement A").unwrap();
    fs::write(&brief_b, "implement B").unwrap();
    let repo_s = repo.to_string_lossy().into_owned();
    let empty = HashSet::new();

    // 1. Duplicate key rejected
    let dup_doc = json!({
        "items": [
            {"key": "a", "title": "A1", "class": "feat", "brief": "brief-a.md"},
            {"key": "a", "title": "A2", "class": "feat", "brief": "brief-b.md"}
        ]
    });
    let err = parse_dag_import_json(&dup_doc, &repo_s, Some(&repo), &empty).unwrap_err();
    assert!(err.contains("duplicate key"), "{err}");

    // 2. Cycle rejected (2-node cycle)
    let cyc_doc = json!({
        "items": [
            {"key": "a", "title": "A", "class": "feat", "brief": "brief-a.md", "after": ["b"]},
            {"key": "b", "title": "B", "class": "unblock", "brief": "brief-b.md", "after": ["a"]}
        ]
    });
    let err = parse_dag_import_json(&cyc_doc, &repo_s, Some(&repo), &empty).unwrap_err();
    assert!(err.contains("cycle"), "{err}");

    // 3. Missing brief rejected
    let miss_doc = json!({
        "items": [
            {"key": "a", "title": "A", "class": "feat", "brief": "brief-a.md"},
            {"key": "b", "title": "B", "class": "docs", "brief": "no-such-brief.md"}
        ]
    });
    let err = parse_dag_import_json(&miss_doc, &repo_s, Some(&repo), &empty).unwrap_err();
    assert!(err.contains("brief file does not exist"), "{err}");

    // 4. Valid DAG accepted
    let ok_doc = json!({
        "items": [
            {
                "key": "a",
                "title": "Base task",
                "class": "unblock",
                "brief": "brief-a.md",
                "doneWhen": "tests pass",
                "files": ["./crates/foo/src/lib.rs"],
                "tier": "write",
                "model": "sol",
                "thinking": "medium"
            },
            {
                "key": "b",
                "title": "Dependent task",
                "class": "feat",
                "brief": "brief-b.md",
                "after": ["a"],
                "files": ["README.md"]
            }
        ]
    });
    let parsed = parse_dag_import_json(&ok_doc, &repo_s, Some(&repo), &empty).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].files, vec!["crates/foo/src/lib.rs".to_string()]);
    assert_eq!(
        parsed[0].start_args(),
        vec!["--worktree", "--tier", "write", "--model", "sol", "--thinking", "medium"]
    );
    assert_eq!(parsed[1].after, vec!["a".to_string()]);

    let _ = fs::remove_dir_all(&dir);
}

#[allow(clippy::too_many_arguments)]
fn make_fill_item(
    id: &str,
    repo: &str,
    state: &str,
    class: &str,
    brief: &str,
    state_since: &str,
    files: &[&str],
    wait_on: &[&str],
) -> WorkItem {
    WorkItem {
        id: id.into(),
        title: format!("task {id}"),
        repo: repo.into(),
        state: state.into(),
        class: class.into(),
        files: files.iter().map(|s| s.to_string()).collect(),
        brief: brief.into(),
        wait_on: wait_on.iter().map(|s| s.to_string()).collect(),
        auto_dispatch: Some(AutoDispatch {
            prompt_file: brief.into(),
            start_args: vec!["--worktree".into()],
            cwd: repo.into(),
            repo: repo.into(),
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        }),
        created_at: state_since.into(),
        updated_at: state_since.into(),
        state_since: state_since.into(),
        ..Default::default()
    }
}

#[test]
fn fill_selection_class_order_out_degree_quota_hotspots_and_target_cap() {
    let dir = temp_dir("fill-select");
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let brief = repo.join("brief.md");
    fs::write(&brief, "do work").unwrap();
    let brief_s = brief.to_string_lossy().into_owned();
    let repo_s = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();

    // Write .delegate.json with target=6, maxInfraDocsShare=0.3, hotspots=["README.md"]
    fs::write(
        repo.join(".delegate.json"),
        r#"{"fill":{"target":6,"maxInfraDocsShare":0.3},"hotspots":["README.md"]}"#,
    )
    .unwrap();

    // 1) Class priority: feat > unblock > infra > docs; classless ignored
    let items = vec![
        make_fill_item("W001", &repo_s, "ready", "", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W002", &repo_s, "ready", "docs", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W003", &repo_s, "ready", "infra", &brief_s, "2026-11-24T02:00:00Z", &[], &[]),
        make_fill_item("W004", &repo_s, "ready", "unblock", &brief_s, "2026-11-24T03:00:00Z", &[], &[]),
        make_fill_item("W005", &repo_s, "ready", "feat", &brief_s, "2026-11-24T04:00:00Z", &[], &[]),
    ];
    let picked = select_fill_candidates(&state, &items, None, &HashSet::new());
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].item.id, "W005");
    assert_eq!(picked[0].active_writes, 0);

    // Missing class row renders 缺类别 at line end without truncation
    let row = TableRow {
        id: "W001".into(),
        repo: "repo".into(),
        title: "一个非常长非常长非常长非常长非常长的标题".into(),
        state: "ready".into(),
        focus: "可派发 1h".into(),
        next: "start --work W001 --prompt-file very/long/path/to/brief.md".into(),
        is_ephemeral: false,
        run_id: String::new(),
        missing_class: items[0].is_missing_class(),
        is_claimed: false,
        is_owner_pending: false,
    };
    let rendered = format_table_row(&row);
    assert!(rendered.ends_with(" · 缺类别"), "{rendered}");
    assert!(rendered.chars().count() <= 100, "{rendered}");

    // 2) Same class: higher out-degree wins over earlier ready time; tie falls back to ready time
    let items_deg = vec![
        make_fill_item("W010", &repo_s, "ready", "feat", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W011", &repo_s, "ready", "feat", &brief_s, "2026-11-24T05:00:00Z", &[], &[]),
        make_fill_item("W012", &repo_s, "blocked", "feat", &brief_s, "2026-11-24T06:00:00Z", &[], &["work_closed:W011"]),
        make_fill_item("W013", &repo_s, "blocked", "feat", &brief_s, "2026-11-24T06:00:00Z", &[], &["work_closed:W011"]),
    ];
    let picked_deg = select_fill_candidates(&state, &items_deg, None, &HashSet::new());
    assert_eq!(picked_deg[0].item.id, "W011");

    // 3) Infra/docs quota: target=6, share=0.3 -> max 2. With 2 active infra/docs, 3rd infra/docs skipped!
    let items_quota = vec![
        make_fill_item("W020", &repo_s, "active", "infra", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W021", &repo_s, "active", "docs", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W022", &repo_s, "ready", "infra", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W023", &repo_s, "ready", "docs", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
    ];
    let picked_quota = select_fill_candidates(&state, &items_quota, None, &HashSet::new());
    assert!(picked_quota.is_empty(), "expected infra/docs quota cap at 2");

    // With 1 active infra, 2nd docs IS allowed
    let items_quota_ok = vec![
        make_fill_item("W020", &repo_s, "active", "infra", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
        make_fill_item("W023", &repo_s, "ready", "docs", &brief_s, "2026-11-24T01:00:00Z", &[], &[]),
    ];
    let picked_quota_ok = select_fill_candidates(&state, &items_quota_ok, None, &HashSet::new());
    assert_eq!(picked_quota_ok.len(), 1);
    assert_eq!(picked_quota_ok[0].item.id, "W023");

    // 4) Hotspot skipping: active touches README.md -> skip W031 (touches README.md), pick W032 (overlaps non-hotspot src/a.rs!)
    let items_hot = vec![
        make_fill_item("W030", &repo_s, "active", "feat", &brief_s, "2026-11-24T01:00:00Z", &["README.md", "src/a.rs"], &[]),
        make_fill_item("W031", &repo_s, "ready", "feat", &brief_s, "2026-11-24T01:00:00Z", &["README.md"], &[]),
        make_fill_item("W032", &repo_s, "ready", "unblock", &brief_s, "2026-11-24T02:00:00Z", &["src/a.rs"], &[]),
    ];
    let picked_hot = select_fill_candidates(&state, &items_hot, None, &HashSet::new());
    assert_eq!(picked_hot.len(), 1);
    assert_eq!(picked_hot[0].item.id, "W032");

    // 5) Target full (6 active writes) -> does not dispatch
    let mut items_full: Vec<WorkItem> = (1..=6)
        .map(|i| {
            make_fill_item(
                &format!("W04{i}"),
                &repo_s,
                "active",
                "feat",
                &brief_s,
                "2026-11-24T01:00:00Z",
                &[],
                &[],
            )
        })
        .collect();
    items_full.push(make_fill_item(
        "W049",
        &repo_s,
        "ready",
        "feat",
        &brief_s,
        "2026-11-24T01:00:00Z",
        &[],
        &[],
    ));
    let picked_full = select_fill_candidates(&state, &items_full, None, &HashSet::new());
    assert!(picked_full.is_empty(), "target=6 full must not dispatch");

    // 6) Read-only active item does NOT count toward target=6 (5 write + 2 read-only = 5 < 6 -> dispatches!)
    let mut items_ro: Vec<WorkItem> = (1..=5)
        .map(|i| {
            make_fill_item(
                &format!("W05{i}"),
                &repo_s,
                "active",
                "feat",
                &brief_s,
                "2026-11-24T01:00:00Z",
                &[],
                &[],
            )
        })
        .collect();
    let mut ro_active = make_fill_item(
        "W056",
        &repo_s,
        "active",
        "feat",
        &brief_s,
        "2026-11-24T01:00:00Z",
        &[],
        &[],
    );
    ro_active.auto_dispatch.as_mut().unwrap().start_args = vec!["--read-only".into()];
    items_ro.push(ro_active);
    items_ro.push(make_fill_item(
        "W059",
        &repo_s,
        "ready",
        "feat",
        &brief_s,
        "2026-11-24T01:00:00Z",
        &[],
        &[],
    ));
    let picked_ro = select_fill_candidates(&state, &items_ro, None, &HashSet::new());
    assert_eq!(picked_ro.len(), 1);
    assert_eq!(picked_ro[0].item.id, "W059");
    assert_eq!(picked_ro[0].active_writes, 5);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn embed_focus_eta_keeps_six_columns_and_100_char_limit() {
    assert_eq!(
        embed_focus_eta("等所有者 Q03", "blocked", "卡所有者Q03"),
        "卡所有者Q03"
    );
    assert_eq!(
        embed_focus_eta("等待 W12 合入", "blocked", "等W12(~04:30)"),
        "等W12(~04:30)"
    );
    let active_long = embed_focus_eta("run long-feature-slug 运行中 15m", "active", "~03:40");
    assert!(active_long.contains("~03:40"), "{active_long}");

    let row = TableRow {
        id: "W015".into(),
        repo: "aia-skills".into(),
        title: "这是一条标题非常长非常长的工作项用来测试一百字上限".into(),
        state: "blocked".into(),
        focus: embed_focus_eta("等待 W12 合入", "blocked", "等W12(~04:30)"),
        next: "start --work W015 --prompt-file docs/w015.md".into(),
        is_ephemeral: false,
        run_id: String::new(),
        missing_class: true,
        is_claimed: false,
        is_owner_pending: false,
    };
    let rendered = format_table_row(&row);
    assert!(rendered.chars().count() <= 100, "len={} {rendered}", rendered.chars().count());
    assert!(rendered.contains("等W12(~04:30)"), "{rendered}");
    assert!(rendered.ends_with(" · 缺类别"), "{rendered}");

    // Wide terminal (180 cols) keeps full title and full next command without premature clipping.
    let wide = format_table_row_with_width(&row, 180);
    assert!(wide.contains("这是一条标题非常长非常长的工作项用来测试一百字上限"), "{wide}");
    assert!(wide.contains("start --work W015 --prompt-file docs/w015.md"), "{wide}");
    assert!(wide.ends_with(" · 缺类别"), "{wide}");
}

#[test]
fn render_card_with_eta_lists_upstream_critical_path() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-work-eta-card-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now = 1_800_000_000_i64;
    let repo = "/work/demo";

    let w1 = WorkItem {
        id: "W001".into(),
        repo: repo.into(),
        title: "上游底座".into(),
        state: "ready".into(),
        class: "feat".into(),
        brief: "docs/w001.md".into(),
        ..Default::default()
    };
    let w2 = WorkItem {
        id: "W002".into(),
        repo: repo.into(),
        title: "下游接线".into(),
        state: "blocked".into(),
        class: "feat".into(),
        brief: "docs/w002.md".into(),
        wait_on: vec!["work_applied:W001".into()],
        ..Default::default()
    };
    let items = vec![w1, w2];
    let model = crate::speed::build_eta_model_in(&state, now);
    let ctx = crate::eta::LiveContext {
        now_ts: now,
        ..Default::default()
    };
    let dag = crate::eta::estimate_work_dag_in(&items, None, &model, &ctx);

    let l0 = render_layer0_summary_with_eta(&HashMap::new(), Some(&dag));
    assert!(l0.contains("推进 "), "{l0}");
    assert!(l0.contains("2写链/深2"), "{l0}");

    let card = render_card_with_eta(&items[1], &items, &state, now, Some(&dag));
    assert!(card.contains("预估："), "{card}");
    assert!(card.contains("上游关键路径：W001 → W002"), "{card}");
    assert!(card.contains("- [W001] 上游底座"), "{card}");
    assert!(card.contains("- [W002] 下游接线"), "{card}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deferred_focus_uses_local_short_time_not_raw_utc_iso() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-work-defer-local-{}-{}",
        std::process::id(),
        epoch() as u64
    ));
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    // Fixed clock: 2026-11-25T19:35:00Z
    let now_ts = parse_iso_or_date_epoch("2026-11-25T19:35:00Z").unwrap();
    let same_day_iso = "2026-11-26T01:12:00Z";
    let future_day_iso = "2026-12-01T00:00:00Z";
    let same_day_ts = parse_iso_or_date_epoch(same_day_iso).unwrap();
    let future_day_ts = parse_iso_or_date_epoch(future_day_iso).unwrap();

    let w_same = WorkItem {
        id: "W064".into(),
        title: "同日暂缓".into(),
        state: "deferred".into(),
        defer_until: same_day_iso.into(),
        ..Default::default()
    };
    let w_future = WorkItem {
        id: "W006".into(),
        title: "跨日暂缓".into(),
        state: "deferred".into(),
        defer_until: future_day_iso.into(),
        ..Default::default()
    };
    let items = vec![w_same, w_future];

    let f_same = focus_for_item(&items[0], &items, &state, now_ts);
    let expected_same = format!(
        "暂缓至 {}",
        crate::eta::format_local_short(same_day_ts, now_ts)
    );
    assert_eq!(f_same, expected_same);
    assert!(!f_same.contains('T'), "must not leak raw UTC ISO: {f_same}");

    let f_future = focus_for_item(&items[1], &items, &state, now_ts);
    let expected_future = format!(
        "暂缓至 {}",
        crate::eta::format_local_short(future_day_ts, now_ts)
    );
    assert_eq!(f_future, expected_future);
    assert!(!f_future.contains('T'), "must not leak raw UTC ISO: {f_future}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unified_work_view_aligns_cli_and_snapshot_counts_including_ephemeral_runs() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-work-unified-{}-{}",
        std::process::id(),
        epoch() as u64
    ));
    let state = dir.join("state");
    let repo = dir.join("demo-repo");
    let runs_dir = repo.join(".local/run/delegate");
    let rdir = runs_dir.join("20261126-033510-unattached-task");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&rdir).unwrap();
    let now_ts = parse_iso_or_date_epoch("2026-11-25T19:35:00Z").unwrap();

    write_json(
        state.join("repos.json"),
        &json!({
            "repos": {
                "demo": {
                    "repo": repo.to_string_lossy(),
                    "runs": runs_dir.to_string_lossy(),
                }
            }
        }),
    )
    .unwrap();
    write_json(
        rdir.join("meta.json"),
        &json!({
            "run": "20261126-033510-unattached-task",
            "name": "未挂工作项任务",
            "mode": "write",
            "workdir": repo.to_string_lossy(),
            "startedAt": "2026-11-25T19:30:00Z",
        }),
    )
    .unwrap();
    fs::write(rdir.join("supervisor.pid"), std::process::id().to_string()).unwrap();

    let items = vec![
        WorkItem {
            id: "W001".into(),
            title: "就绪项".into(),
            repo: repo.to_string_lossy().into_owned(),
            state: "ready".into(),
            class: "feat".into(),
            brief: "docs/w001.md".into(),
            state_since: "2026-11-25T13:35:00Z".into(),
            ..Default::default()
        },
        WorkItem {
            id: "W002".into(),
            title: "暂缓项".into(),
            repo: repo.to_string_lossy().into_owned(),
            state: "deferred".into(),
            class: "feat".into(),
            defer_until: "2026-12-01T00:00:00Z".into(),
            ..Default::default()
        },
    ];

    let model = crate::speed::build_eta_model_in(&state, now_ts);
    let ctx = crate::eta::LiveContext {
        now_ts,
        ..Default::default()
    };
    let view = build_unified_work_view(items, &state, now_ts, None, &model, &ctx, true);

    // Both CLI rows and snapshot JSON include the unattached ephemeral run (`R:...`).
    assert_eq!(view.counts.get("active").copied().unwrap_or(0), 1);
    assert_eq!(view.counts.get("ready").copied().unwrap_or(0), 1);
    assert_eq!(view.counts.get("deferred").copied().unwrap_or(0), 1);
    assert_eq!(view.all_rows.len(), view.snapshot_items_json.len());
    let snap_active = view
        .snapshot_items_json
        .iter()
        .filter(|v| s(v, "state") == "active")
        .count();
    assert_eq!(snap_active, 1, "snapshot JSON must include unattached active run");
    assert!(
        view.snapshot_items_json
            .iter()
            .any(|v| b(v, "ephemeral") && s(v, "id").starts_with("R:")),
        "snapshot JSON missing ephemeral R: item"
    );
    // Ready focus wording is unambiguous (`就绪 6h，预计耗时 ...`).
    let ready_row = view.all_rows.iter().find(|r| r.id == "W001").unwrap();
    assert!(
        ready_row.focus.contains("就绪 6h") && ready_row.focus.contains("预计耗时"),
        "unexpected ready focus: {}",
        ready_row.focus
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn after_applied_blocks_during_scout_and_question_and_unblocks_after_reply_chain_applied() {
    let dir = temp_dir("after-applied-scout-question-reply-chain");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let wt_dir = dir.join("wt-reply");
    let runs_dir = repo.join(".local/run/delegate");
    let r1 = runs_dir.join("20261127-220108-parent-task");
    let r2 = runs_dir.join("20261127-221702-reply-round");
    let r3 = runs_dir.join("20261127-223000-rework-round");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&r1).unwrap();

    let run_git = |cwd: &Path, args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} in {} failed", cwd.display());
    };
    run_git(&repo, &["init", "-q"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    fs::write(repo.join("f.txt"), "v0\n").unwrap();
    run_git(&repo, &["add", "f.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "init"]);
    let base_sha = git_text(&repo, &["rev-parse", "HEAD"]).unwrap();

    let runs_key = fs::canonicalize(&runs_dir).unwrap().to_string_lossy().into_owned();
    let repo_key = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();
    write_json(
        state.join("repos.json"),
        &json!({"repos": {runs_key.clone(): {"repo": repo_key.clone(), "runs": runs_key}}}),
    )
    .unwrap();

    // Defense-in-depth check: empty path must never resolve cwd's git HEAD.
    assert_eq!(read_git_head(Path::new("")), None);

    // 1. Scouting phase: `.scouting` present, no worktree.path, no netBase -> must NOT be applied.
    write_json(
        r1.join("meta.json"),
        &json!({
            "run": "20261127-220108-parent-task",
            "mode": "write",
            "startedNs": 1000u64,
            "worktree": {"source": repo_key},
            "netBase": null,
        }),
    )
    .unwrap();
    fs::write(r1.join(".scouting"), "1").unwrap();
    fs::write(r1.join("supervisor.pid"), std::process::id().to_string()).unwrap();

    let now_iso = iso();
    let mut items = vec![WorkItem {
        id: "W227".into(),
        title: "downstream-after-applied".into(),
        repo: repo_key.clone(),
        state: "blocked".into(),
        wait_on: vec!["run_applied:20261127-220108-parent-task".into()],
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso,
        ..Default::default()
    }];

    assert!(!is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(!rec.changed);
        assert_eq!(items[0].state, "blocked");
    }

    // 2. Scout returned a question (`scoutQuestion: true`, `summary.json` answered/question,
    //    `exit_code = 0`, `worktree.path` missing, `netBase: null`) -> must NOT be applied.
    let _ = fs::remove_file(r1.join(".scouting"));
    let _ = fs::remove_file(r1.join("supervisor.pid"));
    let r1_meta = json!({
        "run": "20261127-220108-parent-task",
        "mode": "write",
        "scoutQuestion": true,
        "startedNs": 1000u64,
        "worktree": {"source": repo_key},
        "netBase": null,
    });
    write_json(r1.join("meta.json"), &r1_meta).unwrap();
    write_json(
        r1.join("summary.json"),
        &json!({"state": "answered", "question": true, "scoutQuestion": true}),
    )
    .unwrap();
    fs::write(r1.join("exit_code"), "0\n").unwrap();

    assert!(!crate::worktree::is_applied_in_repo_readonly(&r1, &r1_meta));
    assert!(!is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(!rec.changed);
        assert_eq!(items[0].state, "blocked");
    }

    // 3. Reply round `r2` starts in a real worktree -> still running, must NOT unblock.
    run_git(
        &repo,
        &["worktree", "add", "-q", "-b", "wt-reply-branch", wt_dir.to_str().unwrap()],
    );
    let wt_key = fs::canonicalize(&wt_dir).unwrap().to_string_lossy().into_owned();
    fs::create_dir_all(&r2).unwrap();
    write_json(
        r2.join("meta.json"),
        &json!({
            "run": "20261127-221702-reply-round",
            "parent": "20261127-220108-parent-task",
            "mode": "write",
            "startedNs": 2000u64,
            "worktree": {"source": repo_key, "path": wt_key},
            "netBase": base_sha,
        }),
    )
    .unwrap();
    fs::write(r2.join("supervisor.pid"), std::process::id().to_string()).unwrap();
    assert!(!is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));

    // 4. `r2` commits in worktree and finishes (not yet merged into source) -> still blocked.
    let _ = fs::remove_file(r2.join("supervisor.pid"));
    fs::write(wt_dir.join("f.txt"), "v1-from-reply\n").unwrap();
    run_git(&wt_dir, &["add", "f.txt"]);
    run_git(&wt_dir, &["commit", "-q", "-m", "reply work"]);
    let r2_head = git_text(&wt_dir, &["rev-parse", "HEAD"]).unwrap();
    write_json(
        r2.join("summary.json"),
        &json!({"state": "delivered", "question": false}),
    )
    .unwrap();
    fs::write(r2.join("exit_code"), "0\n").unwrap();
    assert!(!is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));

    // 5. Rework round `r3` (child of `r2`) exists and is unapplied -> even if `r2` had `.applied`,
    //    chain is not finally applied until `r3` is applied.
    fs::create_dir_all(&r3).unwrap();
    write_json(
        r3.join("meta.json"),
        &json!({
            "run": "20261127-223000-rework-round",
            "parent": "20261127-221702-reply-round",
            "mode": "write",
            "startedNs": 3000u64,
            "worktree": {"source": repo_key, "path": wt_key},
            "netBase": base_sha,
        }),
    )
    .unwrap();
    write_json(
        r3.join("summary.json"),
        &json!({"state": "delivered", "question": false}),
    )
    .unwrap();
    fs::write(r3.join("exit_code"), "0\n").unwrap();
    assert!(!is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));

    // 6. Merge the reply/rework branch into source repo HEAD -> `is_run_applied` on parent `r1`
    //    now returns true and W227 transitions to `ready`.
    run_git(&repo, &["merge", "--ff-only", "-q", &r2_head]);
    assert!(is_run_applied("20261127-220108-parent-task", &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(rec.changed);
        assert_eq!(items[0].state, "ready");
    }

    // 7. `detect_applied` on `r3` also propagates `.applied` all the way up to `r2` and `r1`
    //    (even though `r1` is a `scoutQuestion` parent with no `worktree.path`).
    let r3_meta = json(r3.join("meta.json"));
    assert!(crate::worktree::detect_applied(&r3, &r3_meta));
    assert!(r3.join(".applied").is_file());
    assert!(r2.join(".applied").is_file());
    assert!(
        r1.join(".applied").is_file(),
        "scoutQuestion parent without worktree.path must receive propagated .applied"
    );
    assert!(!s(&json(r1.join("meta.json")), "appliedAt").is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn human_verify_enters_verify_without_runs_when_unbriefed_and_never_auto_closes() {
    let dir = temp_dir("human-verify-state");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now_ep = epoch() as i64;

    // Normalization accepts non-empty human:<text> and rejects empty/multiline
    assert_eq!(
        normalize_verify_condition("human:核对演示环境登录").unwrap(),
        "human:核对演示环境登录"
    );
    assert!(normalize_verify_condition("human:   ").is_err());
    assert!(normalize_verify_condition("human:line1\nline2").is_err());

    let mut items = vec![
        // W001: unbriefed, unrun, human: verify -> enters and stays `verify`
        WorkItem {
            id: "W001".into(),
            title: "人工确认配置".into(),
            repo: "/work/demo".into(),
            state: "ready".into(),
            verify_on: vec!["human:核对演示环境登录".into()],
            state_since: "2026-11-28T00:00:00Z".into(),
            ..Default::default()
        },
        // W002: WITH brief, unrun, human: verify -> stays `ready`
        WorkItem {
            id: "W002".into(),
            title: "需派活后人工确认".into(),
            repo: "/work/demo".into(),
            state: "ready".into(),
            brief: "docs/w002.md".into(),
            verify_on: vec!["human:核对上线结果".into()],
            state_since: "2026-11-28T00:00:00Z".into(),
            ..Default::default()
        },
    ];

    let rec = reconcile_all_locked_full(&state, &mut items, None, None, false);
    assert!(rec.changed);
    assert_eq!(items[0].state, "verify");
    assert_eq!(items[1].state, "ready");

    // Reconcile again: W001 never auto-closes!
    let rec2 = reconcile_all_locked_full(&state, &mut items, None, None, false);
    assert!(!rec2.changed);
    assert_eq!(items[0].state, "verify");

    // Condition evaluates to satisfied=false with 待人工确认
    let ev = evaluate_condition("human:核对演示环境登录", &items[0], &items, &state, now_ep);
    assert!(!ev.satisfied);
    assert_eq!(ev.detail, "待人工确认：核对演示环境登录");

    // Focus shows 待验(<text>) when done_when is empty
    let focus = focus_for_item(&items[0], &items, &state, now_ep);
    assert!(focus.contains("待验(核对演示环境登录)"), "got: {focus}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unbriefed_unrun_ready_item_has_no_eta_and_no_start_command() {
    let dir = temp_dir("unbriefed-no-eta");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();
    let now = 1_800_000_000_i64;
    let repo = "/work/demo";

    let w1 = WorkItem {
        id: "W001".into(),
        repo: repo.into(),
        title: "纯人工跟进项".into(),
        state: "ready".into(),
        class: "feat".into(),
        state_since: "2026-11-28T00:00:00Z".into(),
        ..Default::default()
    };
    let items = vec![w1.clone()];
    let model = crate::speed::build_eta_model_in(&state, now);
    let ctx = crate::eta::LiveContext {
        now_ts: now,
        ..Default::default()
    };
    let dag = crate::eta::estimate_work_dag_in(&items, None, &model, &ctx);
    assert_eq!(dag.write_chains, 0);
    let ie = dag.items.iter().find(|x| x.id == "W001").unwrap();
    assert_eq!(ie.short_text, "-");
    assert_eq!(ie.focus_badge, "-");

    let ready_cmd = ready_command_for(&w1);
    assert!(
        ready_cmd.contains("无任务说明：补 delegate work wait W001 --brief <文件> 再派，或直接 delegate work close W001 --evidence \"…\""),
        "got: {ready_cmd}"
    );
    assert!(!ready_cmd.contains("delegate start"), "got: {ready_cmd}");

    let next_act = next_action_for(&w1, &items, &state);
    assert_eq!(
        next_act,
        "work wait W001 --brief <文件> 或 work close W001 --evidence \"…\""
    );

    let focus = focus_for_item(&w1, &items, &state, now);
    assert!(focus.contains("缺说明"), "got: {focus}");

    let card = render_card_with_eta(&w1, &items, &state, now, Some(&dag));
    assert!(!card.contains("预计耗时"), "got: {card}");
    assert!(!card.contains("现派"), "got: {card}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn owner_act_card_renders_delivery_location_only_when_configured() {
    let dir = temp_dir("owner-delivery-loc");
    let state = dir.join("state");
    let repo_cfg = dir.join("repo-cfg");
    let repo_plain = dir.join("repo-plain");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_cfg).unwrap();
    fs::create_dir_all(&repo_plain).unwrap();
    write_json(repo_cfg.join(".delegate.json"), &json!({"ownerDrop": ["tmp/"]})).unwrap();

    let q_act_repo = WorkItem {
        id: "Q01".into(),
        title: "提供凭据".into(),
        repo: repo_cfg.to_string_lossy().into_owned(),
        state: "attention".into(),
        owner: Some(OwnerInfo {
            kind: "act".into(),
            ask: "请建好演示应用凭据".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let card1 = render_card(&q_act_repo, std::slice::from_ref(&q_act_repo), &state, 0);
    assert!(
        card1.contains("交付位置：本机材料可放 tmp/，主控会自动看到（跨机或网页操作请在对话说一声）"),
        "got: {card1}"
    );

    let mut q_act_custom = q_act_repo.clone();
    q_act_custom.owner.as_mut().unwrap().drop_path = "tmp/secret/demo-oauth".into();
    let card2 = render_card(&q_act_custom, std::slice::from_ref(&q_act_custom), &state, 0);
    assert!(
        card2.contains("交付位置：本机材料可放 tmp/secret/demo-oauth，主控会自动看到（跨机或网页操作请在对话说一声）"),
        "got: {card2}"
    );

    let mut q_nod = q_act_repo.clone();
    q_nod.owner.as_mut().unwrap().kind = "nod".into();
    let card3 = render_card(&q_nod, std::slice::from_ref(&q_nod), &state, 0);
    assert!(!card3.contains("交付位置："), "got: {card3}");

    let mut q_plain = q_act_repo.clone();
    q_plain.repo = repo_plain.to_string_lossy().into_owned();
    let card4 = render_card(&q_plain, std::slice::from_ref(&q_plain), &state, 0);
    assert!(!card4.contains("交付位置："), "got: {card4}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn work_wait_validates_run_and_owner_refs_and_clear_preserves_auto_dispatch() {
    // Reject newline-injected run id (`by\n<run-id>`), whitespace, and bad owner refs
    assert!(parse_wait_conditions(
        &["W001".into(), "--after-delivered".into(), "by\n20261128-120000-demo".into()],
        true,
    )
    .is_err());
    assert!(parse_wait_conditions(
        &["W001".into(), "--after-applied".into(), "bad run id".into()],
        true,
    )
    .is_err());
    assert!(parse_wait_conditions(
        &["W001".into(), "--after-delivered".into(), "".into()],
        true,
    )
    .is_err());
    assert!(parse_wait_conditions(
        &["W001".into(), "--wait-owner".into(), "Q01\nextra".into()],
        true,
    )
    .is_err());
    assert!(parse_wait_conditions(
        &["W001".into(), "--wait-owner".into(), "W005".into()],
        true,
    )
    .is_err());

    // Valid refs succeed
    let ok = parse_wait_conditions(
        &[
            "W001".into(),
            "--clear".into(),
            "--after-delivered".into(),
            "20261128-120000-demo".into(),
        ],
        true,
    )
    .unwrap();
    assert!(ok.wf.clear_wait);
    assert!(!ok.wf.clear_auto);
    assert_eq!(ok.wf.wait_on, vec!["run_delivered:20261128-120000-demo"]);

    // `--no-auto` works and cannot combine with `--auto`
    let ok_no_auto = parse_wait_conditions(&["W001".into(), "--no-auto".into()], true).unwrap();
    assert!(ok_no_auto.wf.clear_auto);
    assert!(parse_wait_conditions(
        &["W001".into(), "--auto".into(), "--no-auto".into()],
        true,
    )
    .is_err());
}

#[test]
fn claim_display_expiry_resurface_and_auto_clear_hooks() {
    let dir = temp_dir("claim-lifecycle");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();

    let now = epoch() as i64;
    let claimed_at = format_epoch(now - 15 * 60, false, "%Y-%m-%dT%H:%M:%SZ");
    let future_until = format_epoch(now + 7200, false, "%Y-%m-%dT%H:%M:%SZ");
    let expired_until = format_epoch(now - 60, false, "%Y-%m-%dT%H:%M:%SZ");

    let r1_id = "20261129-120643-6365";
    let r1 = runs_dir.join(r1_id);
    fs::create_dir_all(&r1).unwrap();
    write_json(
        r1.join("meta.json"),
        &json!({
            "run": r1_id,
            "name": "host-wrapper-english",
            "mode": "write",
            "workdir": repo,
            "startedAt": claimed_at,
        }),
    )
    .unwrap();
    write_json(r1.join("summary.json"), &json!({"state": "rejected"})).unwrap();
    fs::write(r1.join("exit_code"), "1\n").unwrap();

    let mut w = WorkItem {
        id: "W301".into(),
        title: "host-wrapper-english".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(),
        origin: "materialize".into(),
        claim_note: "工作树里跑真实评测".into(),
        claim_at: claimed_at.clone(),
        claim_until: future_until.clone(),
        created_at: claimed_at.clone(),
        updated_at: claimed_at.clone(),
        state_since: claimed_at.clone(),
        ..Default::default()
    };
    w.add_run(r1_id, Some(&r1), Some(&repo.to_string_lossy()));

    // Active claim displays 「主控处理中：<note>（已 N 分钟）」 and is excluded from attention count.
    let focus = focus_for_item(&w, std::slice::from_ref(&w), &state, now);
    assert_eq!(focus, "主控处理中：工作树里跑真实评测（已 15 分钟）");
    let model = crate::speed::load_or_refresh_eta_model_in(&state, now, false);
    let ctx = crate::eta::LiveContext::capture_readonly_with_work(
        &state,
        now,
        std::slice::from_ref(&r1),
        HashMap::new(),
        None,
        std::slice::from_ref(&w),
    );
    let view = build_unified_work_view(vec![w.clone()], &state, now, None, &model, &ctx, true);
    assert_eq!(view.counts.get("attention").copied().unwrap_or(0), 0);
    assert_eq!(view.counts.get("claimed").copied().unwrap_or(0), 1);
    assert_eq!(view.all_rows[0].focus, "主控处理中：工作树里跑真实评测（已 15 分钟）");
    assert!(!view.all_rows[0].focus.contains("卡主控"));
    assert_eq!(view.snapshot_items_json[0]["claimed"], json!(true));
    assert_eq!(
        view.snapshot_items_json[0]["claimLabel"],
        json!("主控处理中：工作树里跑真实评测（已 15 分钟）")
    );

    // Claim expiry clears claim on reconcile and re-surfaces item in attention.
    let mut expired_items = vec![WorkItem {
        claim_until: expired_until,
        ..w.clone()
    }];
    let rec = reconcile_all_locked_full(&state, &mut expired_items, None, None, false);
    assert!(rec.changed);
    assert!(expired_items[0].claim_note.is_empty());
    assert_eq!(expired_items[0].state, "attention");
    let focus_after = focus_for_item(&expired_items[0], &expired_items, &state, now);
    assert!(!focus_after.contains("主控处理中"), "got: {focus_after}");

    // Clear claim helper (used by apply/reply/stop/clean/close/drop/defer).
    let mut w_clear = w.clone();
    w_clear.run_claims.insert(
        r1_id.into(),
        RunClaim {
            note: "run-level".into(),
            at: claimed_at.clone(),
            until: future_until.clone(),
        },
    );
    assert!(w_clear.clear_claims_for_run(r1_id));
    assert!(w_clear.claim_note.is_empty());
    assert!(w_clear.run_claims.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn adopted_scout_runs_do_not_produce_question_and_auto_close() {
    let dir = temp_dir("scout-adopted-close");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    write_json(
        state.join("repos.json"),
        &json!([{ "path": repo, "runsDir": runs_dir }]),
    )
    .unwrap();

    let now = epoch() as i64;
    let ts = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    // 1) Legacy scout run: `探路-*` with `question: true` in summary.json + `repliedAt` & `.delivered`
    //    (writer already cleaned/archived, matching the 6 real norvane scout runs).
    let s1_id = "20261129-062918-探路-step3-base-agent";
    let s1 = runs_dir.join(s1_id);
    fs::create_dir_all(&s1).unwrap();
    write_json(
        s1.join("meta.json"),
        &json!({
            "run": s1_id,
            "name": "探路-step3-base-agent",
            "mode": "read-only",
            "workdir": repo,
            "startedAt": ts,
            "repliedAt": ts,
            "resultReadAt": ts,
        }),
    )
    .unwrap();
    write_json(s1.join("summary.json"), &json!({"state": "answered", "question": true})).unwrap();
    fs::write(s1.join("exit_code"), "0\n").unwrap();
    touch(s1.join(".delivered"));

    // 2) Live two-step scout run whose sibling writer adopted the map (no `repliedAt` on scout yet).
    let s2_id = "20261129-100000-探路-live-feature";
    let s2 = runs_dir.join(s2_id);
    fs::create_dir_all(&s2).unwrap();
    write_json(
        s2.join("meta.json"),
        &json!({
            "run": s2_id,
            "name": "探路-live-feature",
            "mode": "read-only",
            "scoutForWrite": true,
            "workdir": repo,
            "startedAt": ts,
        }),
    )
    .unwrap();
    write_json(s2.join("summary.json"), &json!({"state": "answered", "question": true})).unwrap();
    fs::write(s2.join("exit_code"), "0\n").unwrap();

    let w2_id = "20261129-100001-live-feature";
    let w2 = runs_dir.join(w2_id);
    fs::create_dir_all(&w2).unwrap();
    write_json(
        w2.join("meta.json"),
        &json!({
            "run": w2_id,
            "name": "live-feature",
            "mode": "write",
            "scoutRun": s2_id,
            "scout": { "run": s2_id, "status": "accepted" },
            "workdir": repo,
            "startedAt": ts,
        }),
    )
    .unwrap();
    write_json(w2.join("summary.json"), &json!({"state": "delivered"})).unwrap();
    fs::write(w2.join("exit_code"), "0\n").unwrap();
    touch(w2.join(".applied"));

    // Neither s1 nor s2 may appear as ephemeral attention rows!
    let eph = ephemeral_run_rows(&[], &state, now);
    assert!(
        !eph.iter().any(|r| r.run_id == s1_id || r.run_id == s2_id),
        "adopted scout runs must not appear in ephemeral table: {:?}",
        eph.iter().map(|r| (&r.id, &r.state, &r.focus)).collect::<Vec<_>>()
    );

    // If a persistent work item references s1, reconcile / --rebuild auto-closes it as 地图已采用.
    let mut work_s1 = WorkItem {
        id: "W401".into(),
        title: "探路-step3-base-agent".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(),
        origin: "materialize".into(),
        created_at: ts.clone(),
        updated_at: ts.clone(),
        state_since: ts.clone(),
        ..Default::default()
    };
    work_s1.add_run(s1_id, Some(&s1), Some(&repo.to_string_lossy()));
    let mut items = vec![work_s1];
    let rec = reconcile_all_locked_full(&state, &mut items, None, None, false);
    assert!(rec.changed);
    assert_eq!(items[0].state, "done");
    assert_eq!(items[0].closed_kind, "auto");
    assert!(items[0].close_evidence.contains("地图已采用"), "{}", items[0].close_evidence);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn replied_round_and_cleaned_materialized_items_auto_close() {
    let dir = temp_dir("replied-round-close");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();

    let now = epoch() as i64;
    let ts = format_epoch(now - 1800, false, "%Y-%m-%dT%H:%M:%SZ");

    // Parent round asked a question and was materialized (like W273); controller replied opening child.
    let p_id = "20261129-100025-901a";
    let c_id = "20261129-100700-d8f6";
    let p_dir = runs_dir.join(p_id);
    let c_dir = runs_dir.join(c_id);
    fs::create_dir_all(&p_dir).unwrap();
    fs::create_dir_all(&c_dir).unwrap();
    write_json(
        p_dir.join("meta.json"),
        &json!({
            "run": p_id,
            "name": "host-wrapper-english",
            "mode": "write",
            "workdir": repo,
            "startedAt": ts,
            "repliedAt": ts,
            "repliedBy": c_id,
        }),
    )
    .unwrap();
    write_json(p_dir.join("summary.json"), &json!({"state": "answered", "question": true})).unwrap();
    fs::write(p_dir.join("exit_code"), "0\n").unwrap();

    write_json(
        c_dir.join("meta.json"),
        &json!({
            "run": c_id,
            "name": "reply to host-wrapper-english",
            "parent": p_id,
            "mode": "write",
            "workdir": repo,
            "startedAt": ts,
        }),
    )
    .unwrap();
    write_json(c_dir.join("summary.json"), &json!({"state": "delivered"})).unwrap();
    fs::write(c_dir.join("exit_code"), "0\n").unwrap();

    // 1) Reconcile on materialized work item for replied parent auto-closes with child run id evidence.
    let mut w_mat = WorkItem {
        id: "W273".into(),
        title: "host-wrapper-english".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(),
        origin: "materialize".into(),
        created_at: ts.clone(),
        updated_at: ts.clone(),
        state_since: ts.clone(),
        ..Default::default()
    };
    w_mat.add_run(p_id, Some(&p_dir), Some(&repo.to_string_lossy()));

    // 2) Materialized item whose run was cleaned (no live dir) also auto-closes instead of turning ready.
    let w_cleaned = WorkItem {
        id: "W274".into(),
        title: "cleaned-question".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "attention".into(),
        origin: "materialize".into(),
        runs: vec!["20261128-010000-old-q".into()],
        cleaned: true,
        created_at: ts.clone(),
        updated_at: ts.clone(),
        state_since: ts.clone(),
        ..Default::default()
    };

    // 3) Replied rejected run on non-materialize work item does not keep attention.
    let rej_id = "20261129-110000-rej";
    let rej_dir = runs_dir.join(rej_id);
    fs::create_dir_all(&rej_dir).unwrap();
    write_json(
        rej_dir.join("meta.json"),
        &json!({
            "run": rej_id,
            "name": "rej-task",
            "mode": "write",
            "workdir": repo,
            "startedAt": ts,
            "repliedAt": ts,
        }),
    )
    .unwrap();
    write_json(rej_dir.join("summary.json"), &json!({"state": "rejected"})).unwrap();
    fs::write(rej_dir.join("exit_code"), "1\n").unwrap();

    let mut items = vec![w_mat, w_cleaned];
    let rec = reconcile_all_locked_full(&state, &mut items, None, None, false);
    assert!(rec.changed);
    assert_eq!(items[0].state, "done");
    assert_eq!(items[0].closed_kind, "auto");
    assert!(
        items[0].close_evidence.contains(c_id),
        "evidence must record continuation run id: {}",
        items[0].close_evidence
    );
    assert_eq!(items[1].state, "done");
    assert_eq!(items[1].closed_kind, "auto");
    assert!(items[1].close_evidence.contains("cleaned"));

    // `other_active_or_question_run_reasons` ignores replied question runs.
    let mut w_check = WorkItem {
        id: "W900".into(),
        title: "chain".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "active".into(),
        ..Default::default()
    };
    w_check.add_run(p_id, Some(&p_dir), Some(&repo.to_string_lossy()));
    let reasons = other_active_or_question_run_reasons(
        &w_check,
        &HashSet::new(),
        std::slice::from_ref(&runs_dir),
        &state,
    );
    assert!(reasons.is_empty(), "replied question must not block apply auto-close: {reasons:?}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pasteable_run_refs_prefix_resolution_and_untruncated_next_command() {
    let r1 = "20261129-120643-探路-host-wrapper-english".to_string();
    let r2 = "20261129-120800-探路-host-wrapper-chinese".to_string();
    let r_dup1 = "20261129-120900-same-slug".to_string();
    let r_dup2 = "20261129-121000-same-slug".to_string();
    let all = vec![r1.clone(), r2.clone(), r_dup1.clone(), r_dup2.clone()];

    // Unique slug is returned in full with NO ellipsis truncation.
    assert_eq!(run_ref_for_command(&r1, &all), "探路-host-wrapper-english");
    assert!(!run_ref_for_command(&r1, &all).contains('…'));
    // Duplicate slug falls back to full run id (never ambiguous or truncated).
    assert_eq!(run_ref_for_command(&r_dup1, &all), r_dup1);
    assert_eq!(run_ref_for_command(&r_dup2, &all), r_dup2);

    // Non-TTY default width (200) keeps full runnable `next` command untruncated.
    let row = TableRow {
        id: "R:探路-host-wrapper-english".into(),
        repo: "norvane".into(),
        title: "探路-host-wrapper-english".into(),
        state: "attention".into(),
        focus: "提问等决定 卡主控".into(),
        next: "delegate reply 探路-host-wrapper-english".into(),
        is_ephemeral: true,
        run_id: r1.clone(),
        missing_class: false,
        is_claimed: false,
        is_owner_pending: false,
    };
    let rendered = format_table_row_with_width(&row, 200);
    assert!(
        rendered.contains("R:探路-host-wrapper-english"),
        "row id must not be truncated: {rendered}"
    );
    assert!(
        rendered.contains("delegate reply 探路-host-wrapper-english"),
        "next command must remain executable verbatim: {rendered}"
    );
    assert!(!rendered.contains("…"));

    // Prefix resolution in a temp runs dir: unique prefix succeeds, ambiguous fails clearly.
    let dir = std::env::temp_dir().join(format!("delegate-work-prefix-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let runs_dir = dir.join("runs");
    fs::create_dir_all(&state).unwrap();
    for rid in [&r1, &r2] {
        let rd = runs_dir.join(rid);
        fs::create_dir_all(&rd).unwrap();
        write_json(
            rd.join("meta.json"),
            &json!({"run": rid, "name": run_slug_part(rid)}),
        )
        .unwrap();
    }
    write_json(
        state.join("repos.json"),
        &json!({"repos": {runs_dir.to_string_lossy().to_string(): {"repo": dir.to_string_lossy().to_string(), "runs": runs_dir.to_string_lossy().to_string()}}}),
    )
    .unwrap();

    // Unique prefix on slug and R: prefix both resolve cleanly.
    let resolved = resolve_run_ref_checked("探路-host-wrapper-eng", &state).unwrap();
    assert_eq!(resolved.file_name().unwrap().to_str().unwrap(), r1);
    let resolved_r = resolve_run_ref_checked("R:探路-host-wrapper-eng", &state).unwrap();
    assert_eq!(resolved_r.file_name().unwrap().to_str().unwrap(), r1);

    // Ambiguous prefix produces a clear error instead of guessing.
    let err = resolve_run_ref_checked("探路-host-wrapper", &state).unwrap_err();
    assert!(err.contains("ambiguous"), "expected ambiguity error, got: {err}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reply_chain_never_satisfies_old_round_for_run_applied_work_applied_or_run_delivered() {
    let dir = temp_dir("reply-chain-never-satisfies-old-round");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    let r1_id = "20261129-130903-a600";
    let r2_id = "20261129-150640-f262";
    let r3_id = "20261129-153000-c999";
    let r1 = runs_dir.join(r1_id);
    let r2 = runs_dir.join(r2_id);
    let r3 = runs_dir.join(r3_id);
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&r1).unwrap();
    fs::create_dir_all(&r2).unwrap();

    let runs_key = fs::canonicalize(&runs_dir).unwrap().to_string_lossy().into_owned();
    let repo_key = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();
    write_json(
        state.join("repos.json"),
        &json!({"repos": {runs_key.clone(): {"repo": repo_key.clone(), "runs": runs_key}}}),
    )
    .unwrap();

    let ts = "2026-11-29T15:06:40Z";
    // Poison r1 with EVERY possible stale applied artifact: `.applied`, `meta.appliedAt`,
    // `history.jsonl` apply event, `events.jsonl` applied event, AND a materialized work item
    // auto-closed with `replied -> r2` plus an explicit work item with stale `w.applied = true`.
    let r1_meta = json!({
        "run": r1_id,
        "name": "host-wrapper-english",
        "mode": "write",
        "startedNs": 1000u64,
        "workdir": repo_key,
        "repliedAt": ts,
        "repliedBy": r2_id,
        "appliedAt": ts,
    });
    write_json(r1.join("meta.json"), &r1_meta).unwrap();
    write_json(r1.join("summary.json"), &json!({"state": "delivered", "question": false})).unwrap();
    fs::write(r1.join("exit_code"), "0\n").unwrap();
    write_json(r1.join(".applied"), &json!({"at": ts, "head": "abc1234", "appliedBy": "detected"})).unwrap();
    write_json(
        state.join("events.jsonl"),
        &json!({"kind": "applied", "run": r1_id, "at": ts}),
    )
    .unwrap();
    let hist_dir = state.join("history").join("demo-000000000000");
    fs::create_dir_all(&hist_dir).unwrap();
    fs::write(
        hist_dir.join("history.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"event": "finish", "run": r1_id, "state": "delivered", "appliedAt": ts}),
            json!({"event": "reply", "run": r1_id, "child": r2_id, "at": ts}),
        ),
    )
    .unwrap();

    // `is_applied_in_repo_readonly` must refuse any replied-to round.
    assert!(!crate::worktree::is_applied_in_repo_readonly(&r1, &r1_meta));

    // Round 2 (r2) is still running (active supervisor.pid).
    write_json(
        r2.join("meta.json"),
        &json!({
            "run": r2_id,
            "parent": r1_id,
            "name": "reply: host-wrapper-english",
            "mode": "write",
            "startedNs": 2000u64,
            "workdir": repo_key,
        }),
    )
    .unwrap();
    fs::write(r2.join("supervisor.pid"), std::process::id().to_string()).unwrap();

    let now_iso = iso();
    let make_auto = |title: &str, cond: &str| WorkItem {
        id: String::new(),
        title: title.into(),
        repo: repo_key.clone(),
        state: "blocked".into(),
        wait_on: vec![cond.into()],
        auto_dispatch: Some(AutoDispatch {
            prompt_file: "/tmp/brief.md".into(),
            start_args: vec!["--worktree".into()],
            cwd: repo_key.clone(),
            repo: repo_key.clone(),
            runs_dir: runs_key.clone(),
            caller: String::new(),
            dispatched_run: String::new(),
        }),
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso.clone(),
        ..Default::default()
    };

    // W001: materialized item auto-closed on reply (`replied -> r2`).
    let mut w1_mat = WorkItem {
        id: "W001".into(),
        title: "host-wrapper-english".into(),
        repo: repo_key.clone(),
        state: "done".into(),
        origin: "materialize".into(),
        closed_kind: "auto".into(),
        close_evidence: format!("replied -> {r2_id}"),
        runs: vec![r1_id.into()],
        applied: false,
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso.clone(),
        ..Default::default()
    };
    w1_mat.run_dirs.insert(r1_id.into(), r1.to_string_lossy().into_owned());

    // W002: explicit item with stale `applied = true` pointing to r1.
    let mut w2_stale_applied = WorkItem {
        id: "W002".into(),
        title: "explicit-stale-applied".into(),
        repo: repo_key.clone(),
        state: "verify".into(),
        runs: vec![r1_id.into()],
        applied: true,
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        state_since: now_iso.clone(),
        ..Default::default()
    };
    w2_stale_applied.run_dirs.insert(r1_id.into(), r1.to_string_lossy().into_owned());

    let mut w279 = make_auto("wait-run-applied", &format!("run_applied:{r1_id}"));
    w279.id = "W279".into();
    let mut w280 = make_auto("wait-work-applied-mat", "work_applied:W001");
    w280.id = "W280".into();
    let mut w281 = make_auto("wait-work-applied-stale", "work_applied:W002");
    w281.id = "W281".into();
    let mut w282 = make_auto("wait-run-delivered", &format!("run_delivered:{r1_id}"));
    w282.id = "W282".into();

    let mut items = vec![w1_mat, w2_stale_applied, w279, w280, w281, w282];

    // While r2 is running: NONE of run_applied, work_applied, or run_delivered may satisfy!
    assert!(!is_run_applied(r1_id, &state, Some(&repo_key)));
    assert!(!is_run_delivered(r1_id, &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(rec.to_auto_dispatch.is_empty(), "must NOT auto-dispatch while r2 active");
        for idx in 2..=5 {
            assert_eq!(items[idx].state, "blocked", "{} should stay blocked", items[idx].id);
        }
    }

    // r2 finishes delivered (NOT applied yet):
    // - `run_delivered:r1` unlocks W282
    // - `run_applied:r1` & `work_applied:*` MUST stay blocked!
    let _ = fs::remove_file(r2.join("supervisor.pid"));
    write_json(r2.join("summary.json"), &json!({"state": "delivered", "question": false})).unwrap();
    fs::write(r2.join("exit_code"), "0\n").unwrap();
    assert!(!is_run_applied(r1_id, &state, Some(&repo_key)));
    assert!(is_run_delivered(r1_id, &state, Some(&repo_key)));

    // Multi-level reply chain `r1 -> r2 -> r3`:
    // Mark r2 replied by r3 (and even give r2 a stale `.applied`!). r3 is delivered, NOT applied.
    write_json(
        r2.join("meta.json"),
        &json!({
            "run": r2_id,
            "parent": r1_id,
            "name": "reply: host-wrapper-english",
            "mode": "write",
            "startedNs": 2000u64,
            "workdir": repo_key,
            "repliedAt": ts,
            "repliedBy": r3_id,
            "appliedAt": ts,
        }),
    )
    .unwrap();
    write_json(r2.join(".applied"), &json!({"at": ts, "head": "def5678"})).unwrap();
    fs::create_dir_all(&r3).unwrap();
    write_json(
        r3.join("meta.json"),
        &json!({
            "run": r3_id,
            "parent": r2_id,
            "name": "reply: host-wrapper-english",
            "mode": "write",
            "startedNs": 3000u64,
            "workdir": repo_key,
        }),
    )
    .unwrap();
    fs::write(r3.join("supervisor.pid"), std::process::id().to_string()).unwrap();

    // While r3 is running: run_applied (r1 & r2), work_applied, AND run_delivered (r1 & r2) are ALL false!
    assert!(!is_run_applied(r1_id, &state, Some(&repo_key)));
    assert!(!is_run_applied(r2_id, &state, Some(&repo_key)));
    assert!(!is_run_delivered(r1_id, &state, Some(&repo_key)));
    assert!(!is_run_delivered(r2_id, &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert!(rec.to_auto_dispatch.is_empty());
        for idx in 2..=5 {
            assert_eq!(items[idx].state, "blocked", "{} must stay blocked while r3 active", items[idx].id);
        }
    }

    // r3 finishes delivered (still NOT applied): W282 (run_delivered) unlocks, W279/W280/W281 stay blocked!
    let _ = fs::remove_file(r3.join("supervisor.pid"));
    write_json(r3.join("summary.json"), &json!({"state": "delivered", "question": false})).unwrap();
    fs::write(r3.join("exit_code"), "0\n").unwrap();
    assert!(!is_run_applied(r1_id, &state, Some(&repo_key)));
    assert!(!is_run_applied(r2_id, &state, Some(&repo_key)));
    assert!(is_run_delivered(r1_id, &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert_eq!(items[2].state, "blocked", "W279 stays blocked until r3 applied");
        assert_eq!(items[3].state, "blocked", "W280 stays blocked until r3 applied");
        assert_eq!(items[4].state, "blocked", "W281 stays blocked until r3 applied");
        assert_eq!(items[5].state, "ready", "W282 unlocks after r3 delivered");
        assert_eq!(
            rec.to_auto_dispatch.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            vec!["W282"]
        );
    }

    // Now r3 (latest round) truly applies -> W279, W280, W281 ALL unlock and queue auto-dispatch!
    write_json(r3.join(".applied"), &json!({"at": ts, "head": "999aaaa", "appliedBy": "delegate"})).unwrap();
    assert!(is_run_applied(r1_id, &state, Some(&repo_key)));
    assert!(is_run_applied(r2_id, &state, Some(&repo_key)));
    assert!(is_run_applied(r3_id, &state, Some(&repo_key)));
    let prefetch = prefetch_reconcile_conditions(&state, &items, &[]);
    {
        let _guard = crate::locks::acquire_state(&state).unwrap();
        let rec = reconcile_all_locked_with_prefetch(&state, &mut items, None, Some(&prefetch));
        assert_eq!(items[2].state, "ready");
        assert_eq!(items[3].state, "ready");
        assert_eq!(items[4].state, "ready");
        let mut dispatched: Vec<&str> = rec.to_auto_dispatch.iter().map(|w| w.id.as_str()).collect();
        dispatched.sort();
        assert_eq!(dispatched, vec!["W279", "W280", "W281"]);
    }

    // Orphan superseded run (repliedAt set, no child anywhere): never satisfies even with `.applied`.
    let r_orphan_id = "20261129-160000-orphan";
    let r_orphan = runs_dir.join(r_orphan_id);
    fs::create_dir_all(&r_orphan).unwrap();
    write_json(
        r_orphan.join("meta.json"),
        &json!({"run": r_orphan_id, "mode": "write", "repliedAt": ts, "appliedAt": ts}),
    )
    .unwrap();
    write_json(r_orphan.join("summary.json"), &json!({"state": "delivered"})).unwrap();
    fs::write(r_orphan.join("exit_code"), "0\n").unwrap();
    write_json(r_orphan.join(".applied"), &json!({"at": ts, "head": "1112222"})).unwrap();
    assert!(!is_run_applied(r_orphan_id, &state, Some(&repo_key)));
    assert!(!is_run_delivered(r_orphan_id, &state, Some(&repo_key)));

    // `work show` associated runs must mark replied/superseded runs as `已续作`, not `已合入`.
    let mut w_show_item = WorkItem {
        id: "W300".into(),
        title: "show-chain".into(),
        repo: repo_key.clone(),
        state: "active".into(),
        runs: vec![r1_id.into(), r3_id.into()],
        ..Default::default()
    };
    w_show_item.run_dirs.insert(r1_id.into(), r1.to_string_lossy().into_owned());
    w_show_item.run_dirs.insert(r3_id.into(), r3.to_string_lossy().into_owned());
    let rendered_show = render_card(&w_show_item, &items, &state, epoch() as i64);
    let r1_line = rendered_show
        .lines()
        .find(|l| l.contains(r1_id))
        .expect("r1 line in work show");
    assert!(r1_line.contains("· 已续作"), "expected 已续作 on r1: {r1_line}");
    assert!(!r1_line.contains("已合入"), "r1 must not show 已合入: {r1_line}");
    let r3_line = rendered_show
        .lines()
        .find(|l| l.contains(r3_id))
        .expect("r3 line in work show");
    assert!(r3_line.contains("· 已合入"), "expected 已合入 on tail r3: {r3_line}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn events_payload_superseded_by_and_history_same_name_do_not_falsely_satisfy_run_applied() {
    let dir = temp_dir("events-payload-and-history-isolation");
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_key = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();

    // 1. Real `events::emit_in` nests `supersededBy` under `payload`:
    //    with no live dir / archive / history, `is_run_applied` must return `false`.
    let old_ev_run = "20261129-110000-superseded-ev";
    let tail_ev_run = "20261129-111000-tail-ev";
    crate::events::emit_in(
        &state,
        old_ev_run,
        &repo_key,
        "applied",
        json!({
            "name": "superseded-ev",
            "appliedBy": "detected",
            "head": "abc1234",
            "supersededBy": tail_ev_run,
        }),
    )
    .unwrap();
    assert!(
        !is_run_applied(old_ev_run, &state, Some(&repo_key)),
        "events.jsonl applied entry with payload.supersededBy must NOT satisfy is_run_applied"
    );

    // Genuine direct `applied` event without `supersededBy` still satisfies `is_run_applied`.
    crate::events::emit_in(
        &state,
        tail_ev_run,
        &repo_key,
        "applied",
        json!({
            "name": "tail-ev",
            "appliedBy": "delegate",
            "head": "def5678",
        }),
    )
    .unwrap();
    assert!(is_run_applied(tail_ev_run, &state, Some(&repo_key)));

    // 2. `folded_history_for_run` isolates unrelated runs sharing the same name / short suffix:
    //    old run applied, new run NOT applied -> querying new run or shared slug/name returns false!
    let hist_dir = state.join("history").join("iso-000000000000");
    fs::create_dir_all(&hist_dir).unwrap();
    let old_same = "20261128-100000-wrapper";
    let new_same = "20261129-120000-wrapper";
    fs::write(
        hist_dir.join("history.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            json!({"event": "finish", "run": old_same, "name": "wrapper", "state": "delivered"}),
            json!({"event": "apply", "run": old_same, "appliedAt": "2026-11-28T10:05:00Z", "appliedHead": "111aaaa"}),
            json!({"event": "finish", "run": new_same, "name": "wrapper", "state": "delivered"}),
        ),
    )
    .unwrap();

    assert!(is_run_applied(old_same, &state, Some(&repo_key)));
    assert!(
        !is_run_applied(new_same, &state, Some(&repo_key)),
        "old run appliedAt must not contaminate newer same-name run"
    );
    assert!(
        !is_run_applied("wrapper", &state, Some(&repo_key)),
        "short name/suffix must resolve to latest unapplied run, not stale applied run"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn applied_unclosed_stays_verify_and_conflict_markers_stay_attention() {
    let dir = temp_dir("applied-verify-and-conflict-attention");
    let state = dir.join("state");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    let repo_key = fs::canonicalize(&repo).unwrap().to_string_lossy().into_owned();
    let ts = "2026-11-30T00:00:00Z";

    // 1. Applied work item with no structural open closure must reconcile from
    //    `ready`/`attention`/`deferred` into `verify` (已合入待结项), NEVER `ready`.
    let mut items = vec![
        WorkItem {
            id: "W292".into(),
            title: "已合入待结项回归".into(),
            repo: repo_key.clone(),
            state: "ready".into(),
            applied: true,
            cleaned: true,
            created_at: ts.into(),
            updated_at: ts.into(),
            state_since: ts.into(),
            ..Default::default()
        },
        WorkItem {
            id: "W293".into(),
            title: "暂缓到期但已合入".into(),
            repo: repo_key.clone(),
            state: "deferred".into(),
            defer_until: "2026-11-29T00:00:00Z".into(),
            applied: true,
            cleaned: true,
            created_at: ts.into(),
            updated_at: ts.into(),
            state_since: ts.into(),
            ..Default::default()
        },
        WorkItem {
            id: "W294".into(),
            title: "前置解锁但已合入".into(),
            repo: repo_key.clone(),
            state: "blocked".into(),
            wait_on: vec!["after_time:2026-11-29T00:00:00Z".into()],
            applied: true,
            cleaned: true,
            created_at: ts.into(),
            updated_at: ts.into(),
            state_since: ts.into(),
            ..Default::default()
        },
    ];
    let now_ep = parse_iso_or_date_epoch("2026-11-30T01:00:00Z").unwrap();
    let rec = reconcile_all_locked_full_at(&state, &mut items, None, None, false, now_ep);
    assert!(rec.changed);
    for w in &items {
        assert_eq!(w.state, "verify", "{} must reconcile to verify, not ready", w.id);
        let focus = focus_for_item(w, &items, &state, now_ep);
        assert!(focus.contains("已合入待结项"), "{}: got focus={focus}", w.id);
        let next = next_action_for(w, &items, &state);
        assert!(next.starts_with(&format!("work close {}", w.id)), "{}: got next={next}", w.id);
    }
    assert!(
        rec.unlocked_ready.is_empty(),
        "already-applied blocked item must not emit work_ready"
    );

    // 2. Run with `.applied` + `summary.json["conflictMarkers"]` is NOT treated as applied
    //    and reconciles work item to `attention` with `合入中（有冲突）`.
    let r_conf_id = "20261130-001000-merge-conflict";
    let r_conf = runs_dir.join(r_conf_id);
    fs::create_dir_all(&r_conf).unwrap();
    write_json(
        r_conf.join("meta.json"),
        &json!({"run": r_conf_id, "mode": "write", "workId": "W305", "appliedAt": ts}),
    )
    .unwrap();
    write_json(
        r_conf.join("summary.json"),
        &json!({"state": "delivered", "conflictMarkers": ["src/app.rs"]}),
    )
    .unwrap();
    write_json(r_conf.join(".applied"), &json!({"at": ts, "head": "aa962f7"})).unwrap();
    fs::write(r_conf.join("exit_code"), "0\n").unwrap();
    assert!(
        !is_single_run_dir_applied(&r_conf),
        "run with conflictMarkers must not count as cleanly applied"
    );

    let mut w305 = WorkItem {
        id: "W305".into(),
        title: "合入冲突项".into(),
        repo: repo_key,
        state: "active".into(),
        runs: vec![r_conf_id.into()],
        applied: true,
        created_at: ts.into(),
        updated_at: ts.into(),
        state_since: ts.into(),
        ..Default::default()
    };
    w305.run_dirs
        .insert(r_conf_id.into(), r_conf.to_string_lossy().into_owned());
    let mut conf_items = vec![w305];
    let _ = reconcile_all_locked_full_at(&state, &mut conf_items, None, None, false, now_ep);
    assert_eq!(conf_items[0].state, "attention");
    assert!(!conf_items[0].applied);
    assert_eq!(conf_items[0].apply_conflicts, vec!["src/app.rs".to_string()]);
    let cfocus = focus_for_item(&conf_items[0], &conf_items, &state, now_ep);
    assert!(cfocus.contains("合入中（有冲突）"), "got focus={cfocus}");
    let cnext = next_action_for(&conf_items[0], &conf_items, &state);
    assert!(cnext.contains("work close W305"), "got next={cnext}");
    assert!(cnext.contains("--sync=agent"), "got next={cnext}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resolve_auto_dispatch_repo_priority_and_legacy_compat() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-auto-dispatch-repo-prio-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let repo_a = dir.join("repo-a");
    let repo_a_sub = repo_a.join("sub");
    let repo_b = dir.join("repo-b");
    let repo_c = dir.join("repo-c");
    let runs_b = repo_b.join(".local/run/delegate");
    let runs_c = repo_c.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_a_sub).unwrap();
    fs::create_dir_all(&runs_b).unwrap();
    fs::create_dir_all(&runs_c).unwrap();

    let repo_a_s = fs::canonicalize(&repo_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_a_sub_s = fs::canonicalize(&repo_a_sub)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_b_s = fs::canonicalize(&repo_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_c_s = fs::canonicalize(&repo_c)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let runs_b_s = fs::canonicalize(&runs_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let runs_c_s = fs::canonicalize(&runs_c)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    write_json(
        state.join("repos.json"),
        &json!({
            "repos": {
                runs_b_s.clone(): { "repo": repo_b_s, "runs": runs_b_s },
                runs_c_s.clone(): { "repo": repo_c_s, "runs": runs_c_s },
            }
        }),
    )
    .unwrap();

    let r1_id = "20261130-010000-r1";
    let r2_id = "20261130-010500-r2";
    let r1_dir = runs_b.join(r1_id);
    let r2_dir = runs_c.join(r2_id);
    fs::create_dir_all(&r1_dir).unwrap();
    fs::create_dir_all(&r2_dir).unwrap();
    write_json(
        r1_dir.join("meta.json"),
        &json!({
            "run": r1_id,
            "mode": "write",
            "worktree": { "source": repo_b_s },
            "repliedBy": r2_id,
        }),
    )
    .unwrap();
    write_json(
        r2_dir.join("meta.json"),
        &json!({
            "run": r2_id,
            "parent": r1_id,
            "mode": "write",
            "worktree": { "source": repo_c_s },
        }),
    )
    .unwrap();

    // Also write a cleaned run only in events.jsonl
    let r_ev_id = "20261130-005000-evonly";
    fs::write(
        state.join("events.jsonl"),
        format!(
            "{}\n",
            json!({"run": r_ev_id, "repo": repo_b_s, "kind": "applied", "payload": {}})
        ),
    )
    .unwrap();

    let w320 = WorkItem {
        id: "W320".into(),
        title: "上游项".into(),
        // Intentionally registered in repo_a while actual run ran in repo_b -> replied in repo_c
        repo: repo_a_s.clone(),
        runs: vec![r1_id.into()],
        ..Default::default()
    };
    let make_ad = |cwd: &str, r: &str| {
        Some(AutoDispatch {
            prompt_file: "/tmp/p.md".into(),
            start_args: vec!["--read-only".into()],
            cwd: cwd.into(),
            repo: r.into(),
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        })
    };

    // 1. Cross-repo --after-applied W320 follows latest run in reply chain -> repo_c
    let w321 = WorkItem {
        id: "W321".into(),
        repo: repo_a_s.clone(),
        repo_explicit: false,
        wait_on: vec!["work_applied:W320".into()],
        auto_dispatch: make_ad(&repo_a_s, &repo_a_s),
        ..Default::default()
    };
    let all = vec![w320.clone(), w321.clone()];
    assert_eq!(
        resolve_auto_dispatch_repo(&w321, &all, &state),
        repo_c_s,
        "work_applied should resolve to chain tail run's repo"
    );

    // 2. Cross-repo --after-applied RUN follows reply chain -> repo_c
    let w322 = WorkItem {
        id: "W322".into(),
        repo: repo_a_s.clone(),
        repo_explicit: false,
        wait_on: vec![format!("run_applied:{r1_id}")],
        auto_dispatch: make_ad(&repo_a_s, &repo_a_s),
        ..Default::default()
    };
    assert_eq!(
        resolve_auto_dispatch_repo(&w322, &all, &state),
        repo_c_s,
        "run_applied should follow reply chain to latest run's repo"
    );

    // 3. Explicit --repo overrides --after-applied predecessor repo
    let w323 = WorkItem {
        id: "W323".into(),
        repo: repo_a_s.clone(),
        repo_explicit: true,
        wait_on: vec!["work_applied:W320".into()],
        auto_dispatch: make_ad(&repo_a_s, &repo_a_s),
        ..Default::default()
    };
    assert_eq!(
        resolve_auto_dispatch_repo(&w323, &all, &state),
        repo_a_s,
        "explicit --repo must take priority over --after-applied"
    );

    // 4. Without --after-applied, falls back to registration repo
    let w324 = WorkItem {
        id: "W324".into(),
        repo: repo_a_s.clone(),
        repo_explicit: false,
        wait_on: vec!["after_time:2026-11-30T00:00:00Z".into()],
        auto_dispatch: make_ad(&repo_a_s, &repo_a_s),
        ..Default::default()
    };
    assert_eq!(resolve_auto_dispatch_repo(&w324, &all, &state), repo_a_s);

    // 5. Cleaned predecessor run resolved from events.jsonl
    let w325 = WorkItem {
        id: "W325".into(),
        repo: repo_a_s.clone(),
        repo_explicit: false,
        wait_on: vec![format!("run_applied:{r_ev_id}")],
        auto_dispatch: make_ad(&repo_a_s, &repo_a_s),
        ..Default::default()
    };
    assert_eq!(resolve_auto_dispatch_repo(&w325, &all, &state), repo_b_s);

    // 6. Legacy item without repo / repoExplicit preserves ad.cwd fallback
    let legacy = WorkItem::from_value(&json!({
        "id": "W099",
        "title": "旧工作项",
        "state": "blocked",
        "waitOn": ["after_time:2026-11-30T00:00:00Z"],
        "autoDispatch": {
            "promptFile": "/tmp/p.md",
            "startArgs": ["--read-only"],
            "cwd": repo_a_sub_s,
            "repo": ""
        }
    }))
    .unwrap();
    assert!(legacy.repo.is_empty());
    assert!(!legacy.repo_explicit);
    assert_eq!(
        resolve_auto_dispatch_repo(&legacy, &all, &state),
        repo_a_sub_s,
        "legacy item without repo in non-git dir must fall back to autoDispatch.cwd"
    );

    // 7. Legacy item without repo whose ad.cwd is a git repo subdir normalizes to git root
    let git_legacy = dir.join("git-legacy");
    let git_legacy_sub = git_legacy.join("nested/sub");
    fs::create_dir_all(&git_legacy_sub).unwrap();
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .arg(&git_legacy)
        .status()
        .unwrap();
    assert!(git_init.success());
    let git_legacy_s = fs::canonicalize(&git_legacy)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let git_legacy_sub_s = fs::canonicalize(&git_legacy_sub)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let legacy_git = WorkItem::from_value(&json!({
        "id": "W100",
        "title": "旧版git子目录工作项",
        "state": "blocked",
        "waitOn": ["after_time:2026-11-30T00:00:00Z"],
        "autoDispatch": {
            "promptFile": "/tmp/p.md",
            "startArgs": ["--read-only"],
            "cwd": git_legacy_sub_s,
            "repo": ""
        }
    }))
    .unwrap();
    assert_eq!(
        resolve_auto_dispatch_repo(&legacy_git, &all, &state),
        git_legacy_s,
        "legacy item without repo in git subdir must normalize to git repo root"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn select_fill_candidates_counts_cross_repo_already_dispatched_against_target_repo() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-fill-cross-repo-count-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let repo_a = dir.join("repo-a");
    let repo_b = dir.join("repo-b");
    let runs_b = repo_b.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&runs_b).unwrap();
    fs::write(repo_b.join(".delegate.json"), r#"{"fill":{"target":1}}"#).unwrap();

    let repo_a_s = fs::canonicalize(&repo_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_b_s = fs::canonicalize(&repo_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let runs_b_s = fs::canonicalize(&runs_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    write_json(
        state.join("repos.json"),
        &json!({
            "repos": {
                runs_b_s.clone(): { "repo": repo_b_s, "runs": runs_b_s },
            }
        }),
    )
    .unwrap();

    let up_run_id = "20261130-020000-up";
    let up_dir = runs_b.join(up_run_id);
    fs::create_dir_all(&up_dir).unwrap();
    write_json(
        up_dir.join("meta.json"),
        &json!({"run": up_run_id, "mode": "write", "worktree": {"source": repo_b_s}}),
    )
    .unwrap();

    let ts = "2026-11-30T02:00:00Z";
    let w_up = WorkItem {
        id: "W001".into(),
        title: "上游项".into(),
        repo: repo_b_s.clone(),
        state: "done".into(),
        runs: vec![up_run_id.into()],
        applied: true,
        created_at: ts.into(),
        updated_at: ts.into(),
        state_since: ts.into(),
        ..Default::default()
    };
    // Registered in repo_a without --repo, waiting on W001 (in repo_b), just entered already_dispatched_ids
    let w_just_dispatched = WorkItem {
        id: "W002".into(),
        title: "本轮跨仓自动派发写项".into(),
        repo: repo_a_s,
        repo_explicit: false,
        state: "ready".into(),
        class: "feat".into(),
        brief: "/tmp/w2.md".into(),
        wait_on: vec!["work_applied:W001".into()],
        auto_dispatch: Some(AutoDispatch {
            prompt_file: "/tmp/w2.md".into(),
            start_args: vec!["--worktree".into()],
            cwd: String::new(),
            repo: String::new(),
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        }),
        created_at: ts.into(),
        updated_at: ts.into(),
        state_since: ts.into(),
        ..Default::default()
    };
    // Another ready fill candidate in repo_b
    let w_fill_cand = WorkItem {
        id: "W003".into(),
        title: "repo_b 待补位写项".into(),
        repo: repo_b_s.clone(),
        state: "ready".into(),
        class: "feat".into(),
        brief: "/tmp/w3.md".into(),
        auto_dispatch: Some(AutoDispatch {
            prompt_file: "/tmp/w3.md".into(),
            start_args: vec!["--worktree".into()],
            cwd: repo_b_s.clone(),
            repo: repo_b_s,
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        }),
        created_at: ts.into(),
        updated_at: ts.into(),
        state_since: ts.into(),
        ..Default::default()
    };

    let items = vec![w_up, w_just_dispatched, w_fill_cand];
    let already: HashSet<String> = ["W002".to_string()].into_iter().collect();
    let selected = select_fill_candidates(&state, &items, None, &already);
    assert!(
        selected.is_empty(),
        "cross-repo already_dispatched write item W002 must count toward repo_b fill.target=1, got: {:?}",
        selected.iter().map(|c| &c.item.id).collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn detect_cross_repo_add_warning_brief_and_path_mentions() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-cross-repo-warn-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let repo_a = dir.join("repo-a");
    let repo_b = dir.join("repo-b");
    let runs_a = repo_a.join(".local/run/delegate");
    let runs_b = repo_b.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo_a.join("src")).unwrap();
    fs::create_dir_all(&runs_a).unwrap();
    fs::create_dir_all(repo_b.join("crates/demo-tui/src")).unwrap();
    fs::create_dir_all(repo_b.join("docs")).unwrap();
    fs::create_dir_all(&runs_b).unwrap();

    fs::write(repo_a.join("src/app.py"), "print('a')\n").unwrap();
    fs::write(repo_b.join("crates/demo-tui/src/ui.rs"), "fn main() {}\n").unwrap();
    let brief_in_b = repo_b.join("docs/plan.md");
    fs::write(&brief_in_b, "修改 crates/demo-tui/src/ui.rs\n").unwrap();
    let brief_outside = dir.join("scratch-plan.md");
    fs::write(&brief_outside, "请修改 `crates/demo-tui/src/ui.rs` 的渲染逻辑\n").unwrap();

    let repo_a_s = fs::canonicalize(&repo_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_b_s = fs::canonicalize(&repo_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let runs_a_s = fs::canonicalize(&runs_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let runs_b_s = fs::canonicalize(&runs_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    write_json(
        state.join("repos.json"),
        &json!({
            "repos": {
                runs_a_s.clone(): { "repo": repo_a_s, "runs": runs_a_s },
                runs_b_s.clone(): { "repo": repo_b_s, "runs": runs_b_s },
            }
        }),
    )
    .unwrap();

    // A. --brief points to repo_b while registered in repo_a -> warns
    let w_brief = detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W001",
        "普通标题",
        "",
        &brief_in_b.to_string_lossy(),
        &[],
    );
    assert!(
        w_brief
            .as_deref()
            .is_some_and(|m| m.contains("--brief") && m.contains("repo-b") && m.contains("--repo")),
        "expected --brief cross-repo warning, got: {w_brief:?}"
    );

    // B. Title mentions path only existing in repo_b -> warns
    let w_title = detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W002",
        "修复 crates/demo-tui/src/ui.rs 布局",
        "",
        "",
        &[],
    );
    assert!(
        w_title
            .as_deref()
            .is_some_and(|m| m.contains("crates/demo-tui/src/ui.rs") && m.contains("repo-b")),
        "expected title path cross-repo warning, got: {w_title:?}"
    );

    // C. External brief mentions path only existing in repo_b -> warns
    let w_ext_brief = detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W003",
        "TUI 渲染调整",
        "",
        &brief_outside.to_string_lossy(),
        &[],
    );
    assert!(
        w_ext_brief
            .as_deref()
            .is_some_and(|m| m.contains("crates/demo-tui/src/ui.rs") && m.contains("repo-b")),
        "expected brief content cross-repo warning, got: {w_ext_brief:?}"
    );

    // D. Path exists in current repo -> no warning
    assert!(detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W004",
        "修改 src/app.py",
        "",
        "",
        &[],
    )
    .is_none());

    // E. Mixed paths (one in repo_a, one in repo_b) -> no warning
    assert!(detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W005",
        "联动 src/app.py 与 crates/demo-tui/src/ui.rs",
        "",
        "",
        &[],
    )
    .is_none());

    // F. Registered in repo_b with brief in repo_b -> no warning
    assert!(detect_cross_repo_add_warning(
        &state,
        &repo_b_s,
        "W006",
        "修改 crates/demo-tui/src/ui.rs",
        "",
        &brief_in_b.to_string_lossy(),
        &[],
    )
    .is_none());

    // G. Duplicate absolute paths in title and done_when are deduplicated (no inflated count)
    let abs_in_b = format!("{repo_b_s}/crates/demo-tui/src/ui.rs");
    let w_dup_abs = detect_cross_repo_add_warning(
        &state,
        &repo_a_s,
        "W007",
        &format!("修改 {abs_in_b}"),
        &format!("确认 {abs_in_b} 通过测试"),
        "",
        &[],
    );
    assert!(
        w_dup_abs
            .as_deref()
            .is_some_and(|m| m.contains("crates/demo-tui/src/ui.rs") && !m.contains("等 2 处")),
        "duplicate absolute path should be deduplicated, got: {w_dup_abs:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auto_dispatch_caller_switches_from_dead_caller_to_current_and_preserves_live_caller() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-work-auto-caller-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();
    let fresh_ts = format_epoch(now - 60, false, "%Y-%m-%dT%H:%M:%SZ");
    let stale_ts = format_epoch(now - 12 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    // Dead PID, expired timestamp, superseded same-harness session, and live recent session.
    write_json(
        state.join("sessions.json"),
        &json!({
            "dead-claude-pid": { "pid": 999999999u64, "lastSeenAt": fresh_ts },
            "expired-claude-ts": { "lastSeenAt": stale_ts },
            "superseded-same-harness": { "pid": 4242u64, "startTicks": 7777u64, "lastSeenAt": fresh_ts },
            "live-agy-orig": { "lastSeenAt": fresh_ts },
        }),
    )
    .unwrap();

    let check = |stored: &str, cur: Option<&str>, harness: Option<(u32, u64)>| {
        let cur_str = cur.unwrap_or("");
        resolve_auto_dispatch_caller_env_with(stored, cur, |c| {
            crate::hook_check::is_caller_alive_in_at(&state, c, now, cur_str, harness)
        })
        .map(str::to_string)
    };

    // 1) Dead PID stored caller + active agy caller -> returns None (inherit agy env & callerSource).
    assert_eq!(check("dead-claude-pid", Some("agy-new-conv"), None), None);

    // 2) Expired timestamp stored caller (> orphan timeout) + active agy caller -> switches to current.
    assert_eq!(check("expired-claude-ts", Some("agy-new-conv"), None), None);

    // 3) Unknown caller not in sessions.json / cursors.json -> switches to current.
    assert_eq!(check("never-seen-claude-9999", Some("agy-new-conv"), None), None);

    // 4) Superseded in same harness (e.g. /clear or new conv in same process) -> switches to current.
    assert_eq!(
        check("superseded-same-harness", Some("agy-new-conv"), Some((4242, 7777))),
        None
    );

    // 5) Live distinct initiator caller -> preserved via explicit DELEGATE_CALLER.
    assert_eq!(
        check("live-agy-orig", Some("other-closer"), None),
        Some("live-agy-orig".to_string())
    );

    // 6) Stored caller matches current caller -> returns None (preserve native callerSource).
    assert_eq!(check("live-agy-orig", Some("live-agy-orig"), None), None);

    // 7) No active current caller -> falls back to stored caller.
    assert_eq!(
        check("dead-claude-pid", None, None),
        Some("dead-claude-pid".to_string())
    );

    // 8) Empty stored caller -> returns None.
    assert_eq!(check("", Some("agy-new-conv"), None), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn create_and_rollback_auto_card_supports_auto_close_on_apply() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-auto-card-test-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();

    let w1 = create_auto_card_in(&state, "修复登录超时", &repo, "manual").unwrap();
    assert_eq!(w1.id, "W001");
    assert_eq!(w1.title, "修复登录超时");
    assert_eq!(w1.origin, "manual");
    assert_eq!(w1.state, "ready");
    assert!(!w1.needs_verify);
    assert!(w1.owner.is_none());
    assert!(!w1.has_open_closure(), "auto card must auto-close on apply/land");

    let w2 = create_auto_card_in(&state, "自动挂卡写任务", &repo, "auto").unwrap();
    assert_eq!(w2.id, "W002");
    assert_eq!(w2.origin, "auto");

    // Rollback removes W002 when it has no runs attached.
    rollback_auto_card_in(&state, &w2.id);
    let items = load_readonly_in(&state);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "W001");

    // Attach a run to W001 -> rollback must NOT delete it.
    {
        let _g = crate::locks::acquire_state(&state).unwrap();
        let mut raw = load_raw(&state);
        raw[0].runs.push("20261130-120000-r1".into());
        save_raw(&state, &raw).unwrap();
    }
    rollback_auto_card_in(&state, &w1.id);
    let after = load_readonly_in(&state);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, "W001");

    // Empty title is rejected.
    assert!(create_auto_card_in(&state, "   ", &repo, "manual").is_err());

    let _ = fs::remove_dir_all(&dir);
}
