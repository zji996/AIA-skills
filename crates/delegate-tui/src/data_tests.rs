use super::*;

#[test]
fn parse_snapshot_json_hydrates_repos_events_and_lane() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 42,
        "repos": [
            {
                "path": "/tmp/demo-repo",
                "runsDir": "/tmp/demo-repo/.local/run/delegate",
                "runs": [
                    {
                        "run": "20261123-120000-demo",
                        "name": "demo",
                        "state": "delivered",
                        "agent": "pi",
                        "mode": "write",
                        "elapsedSeconds": 12
                    }
                ],
                "cleanedNotes": []
            }
        ],
        "events": [
            {
                "seq": 42,
                "ts": "2026-11-23T12:00:00Z",
                "run": "20261123-120000-demo",
                "repo": "/tmp/demo-repo",
                "event": "delivered",
                "detail": {"name": "demo"}
            }
        ],
        "lane": {
            "maxHeavy": 2,
            "heavyJobs": 4,
            "active": [],
            "queued": []
        },
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    assert_eq!(snap.repos.len(), 1);
    assert_eq!(snap.repos[0].runs.len(), 1);
    assert_eq!(snap.repos[0].runs[0].run, "20261123-120000-demo");
    assert_eq!(snap.repos[0].runs[0].state, "delivered");
    assert_eq!(snap.events.len(), 1);
    assert_eq!(snap.events[0].seq, 42);
    assert_eq!(snap.lane.max_heavy, Some(2));
}

#[test]
fn shared_pending_classification_fixture_matches_tui_groups() {
    let fixture_raw = include_str!("../../../tests/fixtures/pending_classification.json");
    let doc: Value = serde_json::from_str(fixture_raw).expect("valid shared fixture json");
    let expected_count = doc["expectedPendingCount"].as_u64().unwrap() as usize;
    let mut expected_pending: Vec<String> = doc["expectedPendingRuns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    expected_pending.sort();
    let mut expected_collected: Vec<String> = doc["expectedCollectedRuns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    expected_collected.sort();

    let mut jsonl = String::new();
    for item in doc["runs"].as_array().unwrap() {
        jsonl.push_str(&item.to_string());
        jsonl.push('\n');
    }
    let repo = parse_status_jsonl_at(
        Path::new("/tmp/fixture-repo"),
        "fixture-repo",
        &jsonl,
        Some(1_795_430_000),
    );

    let mut actual_pending: Vec<String> = repo
        .runs
        .iter()
        .filter(|r| r.group == GroupKind::Pending)
        .map(|r| r.run.clone())
        .collect();
    actual_pending.sort();
    let mut actual_collected: Vec<String> = repo
        .runs
        .iter()
        .filter(|r| r.group == GroupKind::Collected)
        .map(|r| r.run.clone())
        .collect();
    actual_collected.sort();

    assert_eq!(repo.count_group(GroupKind::Pending), expected_count);
    assert_eq!(actual_pending, expected_pending);
    assert_eq!(actual_collected, expected_collected);
    assert_eq!(GroupKind::Collected.label(), "已收取");
}

#[test]
fn parse_switch_agy_account_output_reports_running_processes_notice() {
    let with_running = r#"{"ok":true,"active":"beta","email":"beta@example.test","runningAgyCount":2,"runningAgy":[{"pid":101,"run":"r1","cmdline":"agy"},{"pid":102,"run":"r2","cmdline":"agy"}]}"#;
    assert_eq!(
        parse_switch_agy_account_output("beta", with_running, "", true, Some(0)).unwrap(),
        "已切到 beta；在跑的 2 个运行用原账号跑完"
    );

    let idle = r#"{"ok":true,"active":"beta","email":"beta@example.test","runningAgyCount":0,"runningAgy":[]}"#;
    assert_eq!(
        parse_switch_agy_account_output("beta", idle, "", true, Some(0)).unwrap(),
        "已切到 beta (beta@example.test)"
    );

    let err_json = r#"{"ok":false,"error":"untracked_live_credentials","message":"live account is untracked"}"#;
    assert_eq!(
        parse_switch_agy_account_output("beta", err_json, "", false, Some(1)).unwrap_err(),
        "live account is untracked"
    );
}

#[test]
fn parse_switch_agy_host_login_output_handles_ok_bare_agy_and_untracked() {
    let ok_json = r#"{"ok":true,"id":"danny","email":"danny@example.test","maskedEmail":"da***@example.test","installedFiles":3}"#;
    assert_eq!(
        parse_switch_agy_host_login_output("danny", ok_json, "", true, Some(0)).unwrap(),
        "主控登录已切至 danny（~/.gemini）"
    );

    let deferred_json = r#"{"ok":true,"deferred":true,"pendingHostLogin":"guimondbuchinsky","currentHost":"danny","runningAgy":[{"pid":1234}],"message":"已预约主控切换至 guimondbuchinsky（下次启动 agy 生效；当前主控仍为 danny）"}"#;
    assert_eq!(
        parse_switch_agy_host_login_output(
            "guimondbuchinsky",
            deferred_json,
            "",
            true,
            Some(0)
        )
        .unwrap(),
        "已预约主控切换至 guimondbuchinsky（下次启动 agy 生效）"
    );

    let cleared_json = r#"{"ok":true,"clearedPending":true,"deferred":false,"id":"danny","currentHost":"danny","message":"danny 已是当前主控登录（已取消待切换预约）"}"#;
    assert_eq!(
        parse_switch_agy_host_login_output("danny", cleared_json, "", true, Some(0)).unwrap(),
        "已取消待切换主控预约"
    );

    let bare_json = r#"{"ok":false,"error":"bare_agy_running","message":"本机 agy 正在运行：pid 1234（01:00 启动）。","runningAgy":[{"pid":1234}]}"#;
    let bare_err =
        parse_switch_agy_host_login_output("danny", bare_json, "", false, Some(1)).unwrap_err();
    assert!(bare_err.contains("pid 1234") && bare_err.contains("按 f"), "{bare_err}");

    let untracked_json = r#"{"ok":false,"error":"untracked_live_credentials","message":"untracked","liveEmail":"jzhou@example.test"}"#;
    let untracked_err =
        parse_switch_agy_host_login_output("danny", untracked_json, "", false, Some(1))
            .unwrap_err();
    assert!(
        untracked_err.contains("jz***@example.test") && untracked_err.contains("未纳入号池"),
        "{untracked_err}"
    );
}

#[test]
fn parse_agy_accounts_value_parses_live_slot_and_host_helpers() {
    let raw = r#"{
        "active": "alpha",
        "liveSlot": "danny",
        "pendingHostLogin": "alpha",
        "liveEmail": "danny@example.test",
        "runningAgy": [
            {"pid": 100, "run": "r-1", "account": "alpha", "cmdline": "agy -p"},
            {"pid": 200, "account": "danny", "cmdline": "agy"}
        ],
        "accounts": [
            {"id": "alpha", "email": "alpha@example.test", "active": true},
            {"id": "danny", "email": "danny@example.test", "active": false}
        ]
    }"#;
    let st = parse_agy_accounts_json(raw);
    assert_eq!(st.live_slot.as_deref(), Some("danny"));
    assert_eq!(st.pending_host_login_slot(), Some("alpha"));
    assert!(st.is_pending_host_login("alpha"));
    assert!(!st.is_pending_host_login("danny"));
    assert_eq!(st.host_login_slot(), Some("danny"));
    assert_eq!(st.host_login_display(), "danny");
    assert!(st.is_host_login("danny"));
    assert!(!st.is_host_login("alpha"));
    assert_eq!(st.bare_running_agy_count(), 1);
    let mut revealed = std::collections::HashSet::new();
    revealed.insert("danny".to_string());
    revealed.insert("alpha".to_string());
    assert_eq!(st.host_login_summary_for(&revealed), "danny→待切alpha");

    // pendingHostLogin equal to liveSlot normalizes to None.
    let same_raw = r#"{"liveSlot":"danny","pendingHostLogin":"danny","accounts":[]}"#;
    assert_eq!(parse_agy_accounts_json(same_raw).pending_host_login_slot(), None);

    // Fallback to case-insensitive liveEmail match when liveSlot is absent.
    let fallback_raw = r#"{
        "active": "alpha",
        "liveEmail": "DANNY@example.test",
        "accounts": [
            {"id": "alpha", "email": "alpha@example.test", "active": true},
            {"id": "danny", "email": "danny@example.test", "active": false}
        ]
    }"#;
    let st_fb = parse_agy_accounts_json(fallback_raw);
    assert_eq!(st_fb.live_slot, None);
    assert_eq!(st_fb.host_login_slot(), Some("danny"));
    assert_eq!(st_fb.host_login_display(), "danny");

    // Untracked email falls back to masked email; empty falls back to 未登录.
    let untracked_raw = r#"{"liveEmail": "mystery@example.test", "accounts": []}"#;
    let st_un = parse_agy_accounts_json(untracked_raw);
    assert_eq!(st_un.host_login_slot(), None);
    assert_eq!(st_un.host_login_display(), "my***@example.test");

    let empty_st = parse_agy_accounts_json(r#"{"accounts": []}"#);
    assert_eq!(empty_st.host_login_display(), "未登录");
}

#[test]
fn parse_snapshot_json_hydrates_disk_health_and_overview_line() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "repos": [],
        "events": [],
        "lane": {"maxHeavy": 2, "heavyJobs": 4, "active": [], "queued": []},
        "dagQueue": [],
        "merges": [],
        "candidates": [],
        "diskHealth": {
            "configured": true,
            "level": "high",
            "primary": {
                "root": "/path/to/primary",
                "totalBytes": 322122547200,
                "usedBytes": 279172874240,
                "availBytes": 42949672960,
                "usedPct": 86.7,
                "level": "high"
            },
            "overflow": {
                "root": "/path/to/overflow",
                "totalBytes": 1099511627776,
                "usedBytes": 439804651110,
                "availBytes": 659706976666,
                "usedPct": 40.0,
                "level": "ok"
            },
            "totalSlots": 4,
            "overflowSlots": ["repo-3", "repo-4"],
            "overflowSlotCount": 2,
            "staleRuns": [
                {
                    "run": "20261125-010000-old",
                    "name": "old-task",
                    "slot": "repo-1",
                    "idleHours": 27,
                    "bytes": 12884901888
                }
            ]
        }
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let dh = snap.disk_health.as_ref().expect("diskHealth parsed");
    assert_eq!(dh.level, "high");
    assert_eq!(dh.overflow_slots.len(), 2);
    assert_eq!(dh.stale_runs.len(), 1);
    assert_eq!(dh.stale_runs[0].name, "old-task");
    let (line, _) = crate::ui_overview::format_overview_disk_line(dh).expect("overview disk line");
    assert!(line.contains("主盘 87%"), "line={line}");
    assert!(line.contains("溢出盘 40%"), "line={line}");
    assert!(line.contains("溢出槽 2"), "line={line}");
    assert!(line.contains("old-task"), "line={line}");
    let alerts = snap.effective_alerts();
    assert!(alerts.iter().any(|a| a.kind == "disk_high"));
    assert!(alerts.iter().any(|a| a.kind == "disk_stale_slot"));
}

#[test]
fn replied_question_with_result_read_is_collected_not_pending() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "repos": [{
            "path": "/tmp/demo",
            "runs": [
                {
                    "run": "20261127-050000-scout-replied",
                    "name": "scout-replied",
                    "state": "answered",
                    "mode": "read-only",
                    "question": true,
                    "resultReadAt": "2026-11-27T05:00:00Z",
                    "repliedAt": "2026-11-27T05:00:01Z"
                },
                {
                    "run": "20261127-050001-scout-unreplied",
                    "name": "scout-unreplied",
                    "state": "answered",
                    "mode": "read-only",
                    "question": true,
                    "resultReadAt": "2026-11-27T05:00:00Z"
                }
            ]
        }],
        "events": [],
        "lane": {"maxHeavy": 2, "heavyJobs": 4, "active": [], "queued": []},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let runs = &snap.repos[0].runs;
    let replied = runs
        .iter()
        .find(|r| r.run == "20261127-050000-scout-replied")
        .expect("replied scout run");
    assert_eq!(replied.group, GroupKind::Collected);
    assert!(!replied.question);

    let unreplied = runs
        .iter()
        .find(|r| r.run == "20261127-050001-scout-unreplied")
        .expect("unreplied scout run");
    assert_eq!(unreplied.group, GroupKind::Pending);
    assert!(unreplied.question);
}

#[test]
fn interrupted_by_now_and_reply_now_surface_in_tui_model_and_rounds() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "repos": [{
            "path": "/tmp/demo",
            "runs": [
                {
                    "run": "20261129-030000-r1",
                    "name": "urgent-work",
                    "state": "stopped",
                    "mode": "write",
                    "interruptedByNow": true,
                    "stoppedReason": "reply_now"
                },
                {
                    "run": "20261129-030010-r2",
                    "name": "reply to urgent-work",
                    "parent": "20261129-030000-r1",
                    "state": "running",
                    "mode": "write",
                    "replyNow": true
                }
            ]
        }],
        "events": [],
        "lane": {"maxHeavy": 2, "heavyJobs": 4, "active": [], "queued": []},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let runs = &snap.repos[0].runs;
    let r2 = runs
        .iter()
        .find(|r| r.run == "20261129-030010-r2")
        .expect("collapsed head run");
    assert!(r2.reply_now);
    assert!(!r2.interrupted_by_now);
    assert_eq!(r2.chain_rounds.len(), 2);
    assert!(r2.chain_rounds[0].interrupted_by_now);
    assert_eq!(r2.chain_rounds[0].state, "stopped");

    // Standalone interrupted run (when no child exists or inspected directly) carries badge & flag.
    let raw_single = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "repos": [{
            "path": "/tmp/demo",
            "runs": [{
                "run": "20261129-030000-r1",
                "name": "urgent-work",
                "state": "stopped",
                "mode": "write",
                "interruptedByNow": true
            }]
        }],
        "events": [],
        "lane": {"maxHeavy": 2, "heavyJobs": 4, "active": [], "queued": []},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap_single = parse_snapshot_json(raw_single, None, None).expect("single snapshot parses");
    let r1 = &snap_single.repos[0].runs[0];
    assert!(r1.interrupted_by_now);
    assert_eq!(r1.state_badge(), "--now停");
}

#[test]
fn tui_models_claimed_deferred_and_adopted_scout_runs_and_work() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "repos": [{
            "path": "/tmp/norvane",
            "runs": [
                {
                    "run": "20261129-120643-6365",
                    "name": "host-wrapper-english",
                    "state": "rejected",
                    "mode": "write",
                    "claim": {
                        "note": "跑真实评测",
                        "at": "2026-11-29T04:40:00Z",
                        "until": "2026-11-29T07:00:00Z",
                        "label": "主控处理中：跑真实评测（已 20 分钟）"
                    }
                },
                {
                    "run": "20261129-112530-742a",
                    "name": "step3-base-agent",
                    "state": "delivered",
                    "mode": "write",
                    "pendingChanges": {"files": 2},
                    "defer": {
                        "reason": "等演练与审阅",
                        "until": "2026-11-29T07:56:00Z",
                        "label": "暂缓至 15:56：等演练与审阅"
                    }
                },
                {
                    "run": "20261129-062918-scout",
                    "name": "探路-step3",
                    "state": "answered",
                    "mode": "read-only",
                    "question": true,
                    "scoutAdoptedBy": "20261129-062918-step3"
                }
            ]
        }],
        "work": [
            {
                "id": "W277",
                "title": "host-wrapper-english",
                "repo": "/tmp/norvane",
                "state": "attention",
                "claimed": true,
                "claimNote": "跑真实评测",
                "claimAt": "2026-11-29T04:40:00Z",
                "claimUntil": "2026-11-29T07:00:00Z",
                "claimLabel": "主控处理中：跑真实评测（已 20 分钟）",
                "focus": "主控处理中：跑真实评测（已 20 分钟）",
                "runs": ["20261129-120643-6365"]
            }
        ],
        "events": [],
        "lane": {"maxHeavy": 2, "heavyJobs": 4, "active": [], "queued": []},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let runs = &snap.repos[0].runs;
    let rc = runs.iter().find(|r| r.run == "20261129-120643-6365").unwrap();
    assert_eq!(rc.state_badge(), "处理中");
    assert!(!rc.is_urgent_pending());
    assert_eq!(rc.claim_label.as_deref(), Some("主控处理中：跑真实评测（已 20 分钟）"));

    let rd = runs.iter().find(|r| r.run == "20261129-112530-742a").unwrap();
    assert_eq!(rd.state_badge(), "暂缓");
    assert!(!rd.is_urgent_pending());
    assert_eq!(rd.defer_label.as_deref(), Some("暂缓至 15:56：等演练与审阅"));

    let rs = runs.iter().find(|r| r.run == "20261129-062918-scout").unwrap();
    assert_eq!(rs.group, GroupKind::Collected);
    assert_eq!(rs.state_badge(), "已采图");

    // Fallback pulse must count 0 controller_pending (claimed/deferred/adopted scout excluded).
    let pulse = snap.effective_pulse();
    assert_eq!(pulse.controller_pending, 0);

    // Work item bucket moves out of NeedsAction into InProgress with 处理中 badge.
    let wc = snap.work_counts();
    assert_eq!(wc.needs_action, 0);
    assert_eq!(wc.in_progress, 1);
    let w = &snap.work[0];
    assert_eq!(w.state_badge(), "处理中");
    assert_eq!(snap.work_live_status(w), "主控处理中：跑真实评测（已 20 分钟）");
}

#[test]
fn superseded_parent_after_child_archived_is_collected_with_zero_alerts() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "generatedEpoch": 1796052900,
        "repos": [{
            "path": "/tmp/demo",
            "runs": [
                {
                    "run": "20261130-121915-line-b-b0-reproject",
                    "name": "line-b-b0-reproject",
                    "state": "delivered",
                    "mode": "write",
                    "applied": false,
                    "finishedAt": "2026-11-30T12:19:00Z",
                    "repliedAt": "2026-11-30T12:48:56Z",
                    "repliedBy": "20261130-124856-0bac",
                    "changes": {"files": 2, "added": 40, "deleted": 10},
                    "pendingChanges": {"files": 2, "added": 40, "deleted": 10}
                },
                {
                    "run": "20261130-110000-continued",
                    "name": "continued-parent",
                    "state": "delivered",
                    "mode": "write",
                    "applied": false,
                    "finishedAt": "2026-11-30T11:00:00Z",
                    "continuedBy": "20261130-113000-child"
                },
                {
                    "run": "20261130-100000-superseded",
                    "name": "superseded-parent",
                    "state": "delivered",
                    "mode": "write",
                    "applied": false,
                    "finishedAt": "2026-11-30T10:00:00Z",
                    "supersededBy": "20261130-104000-tail"
                }
            ]
        }],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let runs = &snap.repos[0].runs;
    assert_eq!(runs.len(), 3);
    for r in runs {
        assert_eq!(
            r.group,
            GroupKind::Collected,
            "superseded run {} must classify as Collected",
            r.run
        );
        assert_eq!(r.state_badge(), "已续作");
        assert!(r.superseded_by.is_some());
    }
    let pulse = snap.effective_pulse();
    assert_eq!(pulse.controller_pending, 0);
    let alerts = snap.effective_alerts();
    assert!(
        alerts.is_empty(),
        "superseded parent runs must not trigger fallback alerts: {alerts:?}"
    );
}

#[test]
fn classify_group_blocked_mainline_respects_applied_cleaned_and_superseded() {
    // Real unapplied, uncleaned blocked_mainline remains Queued.
    assert_eq!(
        classify_group("blocked_mainline", "write", false, false, false, false, false, false, false),
        GroupKind::Queued
    );
    // Applied but uncleaned -> MergedUncleaned (converged history, not Queued).
    assert_eq!(
        classify_group("blocked_mainline", "write", true, false, false, false, false, false, false),
        GroupKind::MergedUncleaned
    );
    // Applied and cleaned -> Collected.
    assert_eq!(
        classify_group("blocked_mainline", "write", true, true, false, false, false, false, false),
        GroupKind::Collected
    );
    // Cleaned only -> Collected.
    assert_eq!(
        classify_group("blocked_mainline", "write", false, true, false, false, false, false, false),
        GroupKind::Collected
    );
    // Superseded -> Collected.
    assert_eq!(
        classify_group("blocked_mainline", "write", false, false, false, false, true, false, false),
        GroupKind::Collected
    );
}

#[test]
fn blocked_mainline_applied_and_cleaned_runs_leave_queued_and_active_table() {
    let raw = r#"{
        "schemaVersion": 1,
        "seq": 1,
        "generatedEpoch": 1796052900,
        "repos": [{
            "path": "/tmp/demo",
            "runs": [
                {
                    "run": "r-bm-applied-cleaned",
                    "name": "bm-applied-cleaned",
                    "state": "blocked_mainline",
                    "mode": "write",
                    "applied": true,
                    "cleaned": true,
                    "finishedAt": "2026-11-30T10:00:00Z"
                },
                {
                    "run": "r-bm-applied-only",
                    "name": "bm-applied-only",
                    "state": "blocked_mainline",
                    "mode": "write",
                    "applied": true,
                    "finishedAt": "2026-11-30T10:10:00Z"
                },
                {
                    "run": "r-bm-applied-at-archive",
                    "name": "bm-applied-at-archive",
                    "state": "blocked_mainline",
                    "mode": "write",
                    "appliedAt": "2026-11-30T10:20:00Z",
                    "finishedAt": "2026-11-30T10:15:00Z"
                },
                {
                    "run": "r-bm-cleaned-only",
                    "name": "bm-cleaned-only",
                    "state": "blocked_mainline",
                    "mode": "write",
                    "cleaned": true,
                    "finishedAt": "2026-11-30T10:30:00Z"
                },
                {
                    "run": "r-bm-live",
                    "name": "bm-live",
                    "state": "blocked_mainline",
                    "mode": "write",
                    "finishedAt": "2026-11-30T10:40:00Z"
                }
            ]
        }],
        "work": [],
        "events": [],
        "lane": {},
        "dagQueue": [],
        "merges": [],
        "candidates": []
    }"#;
    let snap = parse_snapshot_json(raw, None, None).expect("snapshot parses");
    let by_id: HashMap<&str, &RunItem> = snap.repos[0]
        .runs
        .iter()
        .map(|r| (r.run.as_str(), r))
        .collect();

    assert_eq!(by_id["r-bm-applied-cleaned"].group, GroupKind::Collected);
    assert_eq!(by_id["r-bm-applied-cleaned"].state_badge(), "已合入");
    assert_eq!(by_id["r-bm-applied-only"].group, GroupKind::MergedUncleaned);
    assert_eq!(by_id["r-bm-applied-only"].state_badge(), "已合入");
    assert_eq!(by_id["r-bm-applied-at-archive"].group, GroupKind::MergedUncleaned);
    assert_eq!(by_id["r-bm-applied-at-archive"].state_badge(), "已合入");
    assert_eq!(by_id["r-bm-cleaned-only"].group, GroupKind::Collected);

    // Unapplied real blocked_mainline remains Queued with 主干阻 badge.
    assert_eq!(by_id["r-bm-live"].group, GroupKind::Queued);
    assert_eq!(by_id["r-bm-live"].state_badge(), "主干阻");

    // Effective pulse queued count only includes the single active unapplied blocked_mainline.
    let pulse = snap.effective_pulse();
    assert_eq!(pulse.queued_runs, 1);
    assert_eq!(pulse.controller_pending, 0);
}
