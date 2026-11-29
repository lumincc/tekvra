//! Specification integration tests for `tekvra-storage` (Tasks `3.1` & `3.2`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use tekvra_protocol::{
    ApprovalScope, GrantLifetime, PermissionMode, QueuedPrompt, RevertScope, TokenUsage,
};
use tekvra_providers::ProviderMessage;
use tekvra_storage::{
    RolloutHeader, RolloutLog, RolloutRecord, SessionSummary, StateIndex, StorageError,
    WorkspaceSnapshotStore, list_turn_ids, rollout_path,
};
use tempfile::TempDir;

#[test]
fn single_writer_lease_partial_line_crash_recovery_fts5_and_retained_output() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&ws).expect("mkdir ws");

    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_crash_test".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: ws.clone(),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_000,
    };

    let mut log = RolloutLog::create(&state_dir, &hdr).expect("create rollout");
    log.append(&RolloutRecord::TurnStarted {
        turn_id: "turn_1".to_string(),
        started_at: 1_700_000_001,
    })
    .expect("append TurnStarted");
    log.append(&RolloutRecord::Message {
        turn_id: "turn_1".to_string(),
        message: ProviderMessage::user_text("Refactor authentication middleware"),
    })
    .expect("append Message");

    // Second concurrent writer MUST fail with `SessionLocked` while `log` is alive!
    let second = RolloutLog::open_and_recover(&state_dir, "thr_crash_test");
    assert!(matches!(second, Err(StorageError::SessionLocked { .. })));

    // Drop first writer to release lease, then simulate crash leaving truncated JSON tail
    drop(log);
    {
        let p = rollout_path(&state_dir, "thr_crash_test");
        let mut f = OpenOptions::new().append(true).open(&p).expect("open raw");
        f.write_all(b"{\"record\":\"message\",\"turn_id\":\"turn_2\",\"unterminated")
            .expect("write partial tail");
    }

    let (recovered_log, records) =
        RolloutLog::open_and_recover(&state_dir, "thr_crash_test").expect("recover after crash");
    assert_eq!(
        records.len(),
        3,
        "header + turn_started + valid message preserved"
    );
    drop(recovered_log);

    // Verify FTS5 full-text search, usage ledger, permission grants, and retained output paging
    index
        .upsert_session(&SessionSummary {
            id: "thr_crash_test".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: ws.clone(),
            project_id: "proj_1".to_string(),
            model: "openai/gpt-5.4-codex".to_string(),
            title: Some("Auth Refactor".to_string()),
            preview: "Refactor authentication middleware".to_string(),
            archived: false,
            created_at: 1_700_000_000,
            updated_at: 1_700_000_010,
        })
        .expect("upsert_session");

    index
        .index_message_text(
            "thr_crash_test",
            "turn_1",
            "user",
            "Refactor authentication middleware with zero downtime",
        )
        .expect("index_message_text");

    let hits = index
        .search_history("authentication", 10)
        .expect("fts5 search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "thr_crash_test");
    assert!(hits[0].snippet.contains("[authentication]"));

    let totals = index
        .record_usage(
            "thr_crash_test",
            "turn_1",
            "openai/gpt-5.4-codex",
            &TokenUsage {
                input_tokens: 500,
                cached_input_tokens: 450,
                output_tokens: 100,
                reasoning_tokens: 30,
                cost_usd: 0.005,
            },
            1_700_000_010,
        )
        .expect("record_usage");
    assert_eq!(totals.input_tokens, 500);

    index
        .save_permission_grant(
            Some(&ws),
            GrantLifetime::Project,
            &ApprovalScope::CommandPrefix {
                tokens: vec!["cargo".to_string(), "test".to_string()],
            },
            1_700_000_011,
        )
        .expect("save grant");
    let grants = index.load_permission_grants(&ws).expect("load grants");
    assert_eq!(grants.len(), 1);

    let out_id = index
        .store_retained_output(
            "thr_crash_test",
            "cargo test",
            "line one\nerror[E0425]: missing symbol\nline three\n",
            1_700_000_012,
        )
        .expect("store_retained_output");
    let regex_page = index
        .query_retained_output(&out_id, 1, 10, Some("E0425"))
        .expect("regex page");
    assert_eq!(regex_page.lines, vec!["2: error[E0425]: missing symbol"]);
}

#[test]
fn multi_turn_workspace_snapshots_fork_and_atomic_conversation_plus_files_revert() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let ws = tmp.path().join("repo");
    fs::create_dir_all(ws.join("src")).expect("mkdir repo/src");

    // Initial workspace state before Turn 2 & Turn 3
    let keep_file = ws.join("src/keep.rs");
    let edit_file = ws.join("src/lib.rs");
    let delete_file = ws.join("src/obsolete.rs");
    fs::write(&keep_file, "pub fn untouched() {}\n").expect("write keep.rs");
    fs::write(&edit_file, "pub fn v1() -> i32 { 1 }\n").expect("write lib.rs");
    fs::write(&delete_file, "pub fn legacy() {}\n").expect("write obsolete.rs");

    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);

    let hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_main".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: fs::canonicalize(&ws).expect("canonical ws"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_100,
    };
    let mut rollout = RolloutLog::create(&state_dir, &hdr).expect("create rollout");
    index
        .upsert_session(&SessionSummary {
            id: "thr_main".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: hdr.cwd.clone(),
            project_id: "proj_repo".to_string(),
            model: hdr.model.clone(),
            title: Some("Main".to_string()),
            preview: "Turn 1".to_string(),
            archived: false,
            created_at: 1_700_000_100,
            updated_at: 1_700_000_100,
        })
        .expect("upsert");

    // Turn 1: read-only conversation turn (target state we will revert back to!)
    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_1".to_string(),
            started_at: 1_700_000_101,
        })
        .expect("t1 start");
    rollout
        .append(&RolloutRecord::Message {
            turn_id: "turn_1".to_string(),
            message: ProviderMessage::user_text("Explain repo layout"),
        })
        .expect("t1 msg");

    // Turn 2: modifies `src/lib.rs` and creates `src/new_mod/added.rs`
    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_2".to_string(),
            started_at: 1_700_000_110,
        })
        .expect("t2 start");
    let added_file = ws.join("src/new_mod/added.rs");
    let snap2 = snapshots
        .capture_paths(
            "thr_main",
            "turn_2",
            &ws,
            &[
                PathBuf::from("src/lib.rs"),
                PathBuf::from("src/new_mod/added.rs"),
            ],
        )
        .expect("snap2");
    rollout
        .append(&RolloutRecord::SnapshotRecorded {
            turn_id: "turn_2".to_string(),
            snapshot_id: snap2.snapshot_id,
        })
        .expect("rec snap2");
    fs::create_dir_all(added_file.parent().expect("parent")).expect("mkdir new_mod");
    fs::write(&edit_file, "pub fn v2() -> i32 { 2 }\n").expect("edit lib.rs v2");
    fs::write(&added_file, "pub fn added() {}\n").expect("create added.rs");

    // Fork session after Turn 2 and verify parent linkage!
    let fork_id = snapshots
        .fork_session(&index, "thr_main", Some("turn_2"), 1_700_000_115)
        .expect("fork after turn_2");
    let fork_summary = index
        .get_session(&fork_id)
        .expect("get fork")
        .expect("fork exists");
    assert_eq!(fork_summary.parent_id.as_deref(), Some("thr_main"));
    assert_eq!(fork_summary.forked_from_turn_id.as_deref(), Some("turn_2"));

    // Turn 3: modifies `src/lib.rs` AGAIN (v3) and deletes `src/obsolete.rs`
    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_3".to_string(),
            started_at: 1_700_000_120,
        })
        .expect("t3 start");
    let snap3 = snapshots
        .capture_paths(
            "thr_main",
            "turn_3",
            &ws,
            &[
                PathBuf::from("src/lib.rs"),
                PathBuf::from("src/obsolete.rs"),
            ],
        )
        .expect("snap3");
    rollout
        .append(&RolloutRecord::SnapshotRecorded {
            turn_id: "turn_3".to_string(),
            snapshot_id: snap3.snapshot_id,
        })
        .expect("rec snap3");
    fs::write(&edit_file, "pub fn v3() -> i32 { 3 }\n").expect("edit lib.rs v3");
    fs::remove_file(&delete_file).expect("delete obsolete.rs");

    // Revert `conversation + files` from `turn_2` onwards (back to end of `turn_1`)!
    drop(rollout);
    let (mut rollout, current_records) =
        RolloutLog::open_and_recover(&state_dir, "thr_main").expect("reopen thr_main");
    let outcome = snapshots
        .revert_from_turn(
            &index,
            &mut rollout,
            &current_records,
            "turn_2",
            RevertScope::ConversationAndFiles,
            1_700_000_130,
        )
        .expect("revert turn_2..turn_3");
    drop(rollout);

    // 1. All 3 touched files MUST match exact pre-turn_2 state:
    assert_eq!(
        fs::read_to_string(&edit_file).expect("read lib.rs"),
        "pub fn v1() -> i32 { 1 }\n"
    );
    assert_eq!(
        fs::read_to_string(&delete_file).expect("read restored obsolete.rs"),
        "pub fn legacy() {}\n"
    );
    assert!(
        !added_file.exists(),
        "newly created file must be deleted on revert"
    );
    assert!(
        !ws.join("src/new_mod").exists(),
        "empty newly created directory cleaned up"
    );
    assert_eq!(
        fs::read_to_string(&keep_file).expect("keep.rs"),
        "pub fn untouched() {}\n"
    );

    // 2. Active rollout rewinds to Turn 1 (Header + Turn 1 start + Turn 1 msg = 3 records)
    let rewound = RolloutLog::read_records_readonly(&state_dir, "thr_main").expect("read rewound");
    assert_eq!(rewound.len(), 3);

    // 3. Abandoned branch remains recoverable in parent-linked storage!
    let branch_id = outcome
        .preserved_branch_session_id
        .expect("abandoned branch saved");
    let branch_records =
        RolloutLog::read_records_readonly(&state_dir, &branch_id).expect("read abandoned branch");
    assert_eq!(branch_records.len(), current_records.len());
}

#[test]
fn usage_aggregates_group_by_model_day_session_with_windows_and_empty_zeros() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let index = StateIndex::open(&state_dir).expect("open StateIndex");

    // Empty ledger: aggregate + rows + totals_since all return zero-shapes.
    let empty = index
        .usage_aggregate(None, tekvra_storage::UsageGroupBy::Model)
        .expect("empty aggregate");
    assert!(empty.is_empty());
    assert!(index.usage_rows_since(None).expect("empty rows").is_empty());
    let totals = index.usage_totals_since(0).expect("empty totals");
    assert_eq!(totals.input_tokens, 0);
    assert_eq!(totals.cost_usd, 0.0);

    // Seed two sessions across two local days and two models.
    let tu = |i: u64, cost: f64| TokenUsage {
        input_tokens: i * 100,
        cached_input_tokens: i * 10,
        output_tokens: i,
        reasoning_tokens: 0,
        cost_usd: cost,
    };
    // Day A: two turns on model-a/session-1, one on model-b/session-2.
    index
        .record_usage("thr_a", "t1", "prov/model-a", &tu(2, 0.010), 1_700_000_000)
        .expect("seed");
    index
        .record_usage("thr_a", "t2", "prov/model-a", &tu(1, 0.002), 1_700_000_100)
        .expect("seed");
    index
        .record_usage("thr_b", "t1", "prov/model-b", &tu(4, 0.020), 1_700_000_200)
        .expect("seed");
    // Day B (next day): model-a on session-1.
    index
        .record_usage(
            "thr_a",
            "t3",
            "prov/model-a",
            &tu(3, 0.003),
            1_700_000_000 + 86_400,
        )
        .expect("seed");

    // Group by model: model-b first (highest cost), totals merge both days.
    let by_model = index
        .usage_aggregate(None, tekvra_storage::UsageGroupBy::Model)
        .expect("by model");
    assert_eq!(by_model.len(), 2);
    assert_eq!(by_model[0].key, "prov/model-b");
    assert!((by_model[0].cost_usd - 0.020).abs() < 1e-9);
    assert_eq!(by_model[1].key, "prov/model-a");
    assert_eq!(by_model[1].input_tokens, (2 + 1 + 3) * 100);
    assert!((by_model[1].cost_usd - 0.015).abs() < 1e-9);

    // Group by day: exactly two rows; day A holds all three early turns (0.010+0.002+0.020),
    // day B holds the next-day turn. Ordered by descending cost.
    let by_day = index
        .usage_aggregate(None, tekvra_storage::UsageGroupBy::Day)
        .expect("by day");
    assert_eq!(by_day.len(), 2);
    assert!((by_day[0].cost_usd - 0.032).abs() < 1e-9);
    assert!((by_day[1].cost_usd - 0.003).abs() < 1e-9);

    // Group by session.
    let by_session = index
        .usage_aggregate(None, tekvra_storage::UsageGroupBy::Session)
        .expect("by session");
    assert_eq!(by_session.len(), 2);
    assert!(by_session.iter().any(|r| r.key == "thr_a"));
    assert!(by_session.iter().any(|r| r.key == "thr_b"));

    // Full-row export keeps per-turn fields, newest first.
    let rows = index.usage_rows_since(None).expect("rows");
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].turn_id, "t3");
    assert_eq!(rows[3].turn_id, "t1");

    // A 1-day window ending "now" excludes the seeded (2023) records entirely.
    let recent = index
        .usage_aggregate(Some(1), tekvra_storage::UsageGroupBy::Model)
        .expect("windowed");
    assert!(recent.is_empty());
    let totals_recent = index
        .usage_totals_since(1_700_000_000)
        .expect("totals since");
    assert_eq!(totals_recent.input_tokens, (2 + 1 + 4 + 3) * 100);
    assert!((totals_recent.cost_usd - 0.035).abs() < 1e-9);

    // delete_session keeps ledger rows (spec'd retention) — aggregates unchanged.
    index.delete_session("thr_b").expect("delete session");
    let by_model_after = index
        .usage_aggregate(None, tekvra_storage::UsageGroupBy::Model)
        .expect("by model after delete");
    assert_eq!(by_model_after.len(), 2);
}

#[test]
fn fork_session_marks_title_once_and_names_untitled_forks() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);

    let titled_hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_titled".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: PathBuf::from("/tmp/titled"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_200,
    };
    let mut titled_log =
        RolloutLog::create(&state_dir, &titled_hdr).expect("create titled rollout");
    titled_log
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_1".to_string(),
            started_at: 1_700_000_201,
        })
        .expect("append turn_1");
    drop(titled_log);
    index
        .upsert_session(&SessionSummary {
            id: "thr_titled".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: titled_hdr.cwd.clone(),
            project_id: "proj".to_string(),
            model: titled_hdr.model.clone(),
            title: Some("Main".to_string()),
            preview: "Turn 1".to_string(),
            archived: false,
            created_at: 1_700_000_200,
            updated_at: 1_700_000_200,
        })
        .expect("upsert titled");

    let first_fork = snapshots
        .fork_session(&index, "thr_titled", None, 1_700_000_210)
        .expect("fork titled parent");
    assert_eq!(
        index
            .get_session(&first_fork)
            .expect("get first fork")
            .expect("first fork exists")
            .title
            .as_deref(),
        Some("Main (fork)")
    );

    let second_fork = snapshots
        .fork_session(&index, &first_fork, None, 1_700_000_220)
        .expect("fork the fork");
    assert_eq!(
        index
            .get_session(&second_fork)
            .expect("get second fork")
            .expect("second fork exists")
            .title
            .as_deref(),
        Some("Main (fork)"),
        "fork marker is not appended twice"
    );

    let untitled_hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_untitled".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: PathBuf::from("/tmp/untitled"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_300,
    };
    drop(RolloutLog::create(&state_dir, &untitled_hdr).expect("create untitled rollout"));
    let untitled_fork = snapshots
        .fork_session(&index, "thr_untitled", None, 1_700_000_310)
        .expect("fork untitled parent");
    assert_eq!(
        index
            .get_session(&untitled_fork)
            .expect("get untitled fork")
            .expect("untitled fork exists")
            .title
            .as_deref(),
        Some("Forked session")
    );
}

#[test]
fn fork_at_turn_excludes_later_turn_and_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let edited = ws.join("notes.txt");
    fs::write(&edited, "v1\n").expect("write notes.txt");

    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_parent".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: fs::canonicalize(&ws).expect("canonical ws"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_400,
    };
    let mut rollout = RolloutLog::create(&state_dir, &hdr).expect("create parent rollout");
    index
        .upsert_session(&SessionSummary {
            id: "thr_parent".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: hdr.cwd.clone(),
            project_id: "proj".to_string(),
            model: hdr.model.clone(),
            title: Some("Main".to_string()),
            preview: "Turn 1".to_string(),
            archived: false,
            created_at: 1_700_000_400,
            updated_at: 1_700_000_400,
        })
        .expect("upsert parent");

    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_1".to_string(),
            started_at: 1_700_000_401,
        })
        .expect("t1 start");
    rollout
        .append(&RolloutRecord::Message {
            turn_id: "turn_1".to_string(),
            message: ProviderMessage::user_text("first"),
        })
        .expect("t1 message");
    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_2".to_string(),
            started_at: 1_700_000_410,
        })
        .expect("t2 start");
    let snap2 = snapshots
        .capture_paths("thr_parent", "turn_2", &ws, &[PathBuf::from("notes.txt")])
        .expect("capture turn_2");
    rollout
        .append(&RolloutRecord::SnapshotRecorded {
            turn_id: "turn_2".to_string(),
            snapshot_id: snap2.snapshot_id.clone(),
        })
        .expect("record turn_2 snapshot");
    fs::write(&edited, "v2\n").expect("edit notes.txt v2");
    rollout
        .append(&RolloutRecord::TurnStarted {
            turn_id: "turn_3".to_string(),
            started_at: 1_700_000_420,
        })
        .expect("t3 start");
    let snap3 = snapshots
        .capture_paths("thr_parent", "turn_3", &ws, &[PathBuf::from("notes.txt")])
        .expect("capture turn_3");
    rollout
        .append(&RolloutRecord::SnapshotRecorded {
            turn_id: "turn_3".to_string(),
            snapshot_id: snap3.snapshot_id,
        })
        .expect("record turn_3 snapshot");
    fs::write(&edited, "v3\n").expect("edit notes.txt v3");
    rollout
        .append(&RolloutRecord::TurnCompleted {
            turn_id: "turn_3".to_string(),
            status: "completed".to_string(),
            usage: TokenUsage::default(),
        })
        .expect("t3 complete");
    drop(rollout);

    let parent_bytes_before =
        fs::read(rollout_path(&state_dir, "thr_parent")).expect("read parent before fork");

    let child_id = snapshots
        .fork_session(&index, "thr_parent", Some("turn_2"), 1_700_000_430)
        .expect("fork at turn_2");

    let child_records =
        RolloutLog::read_records_readonly(&state_dir, &child_id).expect("read child rollout");
    let RolloutRecord::Header(child_hdr) = &child_records[0] else {
        panic!("child rollout must start with a header");
    };
    assert_eq!(child_hdr.session_id, child_id);
    assert_eq!(child_hdr.parent_session_id.as_deref(), Some("thr_parent"));
    assert_eq!(child_hdr.forked_from_turn_id.as_deref(), Some("turn_2"));
    assert_eq!(child_hdr.cwd, hdr.cwd);
    assert_eq!(child_hdr.model, hdr.model);
    assert!(
        child_records.iter().all(|record| match record {
            RolloutRecord::Header(_) => true,
            RolloutRecord::TurnStarted { turn_id, .. }
            | RolloutRecord::Message { turn_id, .. }
            | RolloutRecord::ToolCard { turn_id, .. }
            | RolloutRecord::SnapshotRecorded { turn_id, .. }
            | RolloutRecord::SteeringNote { turn_id, .. }
            | RolloutRecord::TurnCompleted { turn_id, .. } => turn_id != "turn_3",
        }),
        "child rollout must not contain any turn_3 record"
    );
    assert_eq!(
        list_turn_ids(&child_records),
        vec!["turn_1".to_string(), "turn_2".to_string()]
    );

    let child_summary = index
        .get_session(&child_id)
        .expect("get child")
        .expect("child index row exists");
    assert_eq!(child_summary.parent_id.as_deref(), Some("thr_parent"));
    assert_eq!(child_summary.forked_from_turn_id.as_deref(), Some("turn_2"));

    let parent_manifests = snapshots
        .list_manifests("thr_parent")
        .expect("parent manifests");
    assert_eq!(parent_manifests.len(), 2);
    let child_manifests = snapshots
        .list_manifests(&child_id)
        .expect("child manifests");
    assert_eq!(child_manifests.len(), 1);
    let mut expected_child_manifest = parent_manifests[0].clone();
    assert_eq!(expected_child_manifest.turn_id, "turn_2");
    expected_child_manifest.session_id.clone_from(&child_id);
    assert_eq!(child_manifests[0], expected_child_manifest);

    let parent_manifests_after = snapshots
        .list_manifests("thr_parent")
        .expect("parent manifests after");
    assert_eq!(parent_manifests_after.len(), 2);
    assert_eq!(
        parent_manifests_after
            .iter()
            .map(|m| m.turn_id.clone())
            .collect::<Vec<_>>(),
        vec!["turn_2".to_string(), "turn_3".to_string()]
    );

    let parent_bytes_after =
        fs::read(rollout_path(&state_dir, "thr_parent")).expect("read parent after fork");
    assert_eq!(
        parent_bytes_after, parent_bytes_before,
        "parent rollout is untouched"
    );
}

#[test]
fn fork_session_without_turn_copies_all_records() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_full".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: PathBuf::from("/tmp/full"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_500,
    };
    let mut rollout = RolloutLog::create(&state_dir, &hdr).expect("create rollout");
    for turn in ["turn_1", "turn_2"] {
        rollout
            .append(&RolloutRecord::TurnStarted {
                turn_id: turn.to_string(),
                started_at: 1_700_000_501,
            })
            .expect("append turn");
        rollout
            .append(&RolloutRecord::Message {
                turn_id: turn.to_string(),
                message: ProviderMessage::user_text(turn),
            })
            .expect("append message");
    }
    drop(rollout);

    let parent_records =
        RolloutLog::read_records_readonly(&state_dir, "thr_full").expect("read parent records");
    let child_id = snapshots
        .fork_session(&index, "thr_full", None, 1_700_000_510)
        .expect("full fork");
    let child_records =
        RolloutLog::read_records_readonly(&state_dir, &child_id).expect("read child records");
    assert_eq!(child_records.len(), parent_records.len());
    assert_eq!(child_records[1..], parent_records[1..]);
    let RolloutRecord::Header(child_hdr) = &child_records[0] else {
        panic!("child rollout must start with a header");
    };
    assert_eq!(child_hdr.parent_session_id.as_deref(), Some("thr_full"));
    assert_eq!(child_hdr.forked_from_turn_id, None);
    let child_summary = index
        .get_session(&child_id)
        .expect("get child")
        .expect("child index row exists");
    assert_eq!(child_summary.forked_from_turn_id, None);
}

#[test]
fn fork_session_unknown_turn_and_missing_parent_have_no_side_effects() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("mkdir state");
    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let snapshots = WorkspaceSnapshotStore::new(&state_dir);
    let hdr = RolloutHeader {
        format_version: 1,
        session_id: "thr_parent".to_string(),
        parent_session_id: None,
        forked_from_turn_id: None,
        cwd: PathBuf::from("/tmp/parent"),
        model: "openai/gpt-5.4-codex".to_string(),
        created_at_epoch_secs: 1_700_000_600,
    };
    let mut rollout = RolloutLog::create(&state_dir, &hdr).expect("create rollout");
    for turn in ["turn_1", "turn_2"] {
        rollout
            .append(&RolloutRecord::TurnStarted {
                turn_id: turn.to_string(),
                started_at: 1_700_000_601,
            })
            .expect("append turn");
    }
    drop(rollout);
    index
        .upsert_session(&SessionSummary {
            id: "thr_parent".to_string(),
            parent_id: None,
            forked_from_turn_id: None,
            cwd: hdr.cwd.clone(),
            project_id: "proj".to_string(),
            model: hdr.model.clone(),
            title: Some("Main".to_string()),
            preview: "Turn 1".to_string(),
            archived: false,
            created_at: 1_700_000_600,
            updated_at: 1_700_000_600,
        })
        .expect("upsert parent");

    let rollout_count = || {
        fs::read_dir(state_dir.join("rollouts"))
            .expect("read rollouts dir")
            .count()
    };
    let files_before = rollout_count();
    let sessions_before = index
        .list_sessions(true, 100, 0)
        .expect("list sessions before")
        .len();

    match snapshots.fork_session(&index, "thr_parent", Some("turn_nope"), 1_700_000_610) {
        Err(StorageError::TurnNotFound { turn_id }) => assert_eq!(turn_id, "turn_nope"),
        other => panic!("expected TurnNotFound, got {other:?}"),
    }
    match snapshots.fork_session(&index, "thr_missing", None, 1_700_000_620) {
        Err(StorageError::SessionNotFound { session_id }) => assert_eq!(session_id, "thr_missing"),
        other => panic!("expected SessionNotFound, got {other:?}"),
    }

    assert_eq!(rollout_count(), files_before, "no new rollout file written");
    assert_eq!(
        index
            .list_sessions(true, 100, 0)
            .expect("list sessions after")
            .len(),
        sessions_before,
        "no new session row written"
    );
}

#[test]
fn session_queue_persists_in_order_replaces_and_cascades_on_delete() {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let index = StateIndex::open(&state_dir).expect("open StateIndex");
    let queued = |id: &str, text: &str, mode: PermissionMode| QueuedPrompt {
        id: id.to_string(),
        text: text.to_string(),
        mode,
        held: false,
    };

    assert!(
        index
            .load_session_queue("thr_q1")
            .expect("empty queue")
            .is_empty(),
        "unknown session has no queued prompts"
    );

    // Save three prompts and read them back in position order, across a reopen.
    let three = vec![
        queued("q_a", "first prompt", PermissionMode::Plan),
        queued(
            "q_b",
            "second prompt\nwith a newline",
            PermissionMode::ReadOnly,
        ),
        queued("q_c", "third prompt", PermissionMode::Auto),
    ];
    index
        .save_session_queue("thr_q1", &three)
        .expect("save three");
    drop(index);
    let index = StateIndex::open(&state_dir).expect("reopen StateIndex");

    let loaded = index.load_session_queue("thr_q1").expect("load three");
    let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["q_a", "q_b", "q_c"]);
    let modes: Vec<PermissionMode> = loaded.iter().map(|p| p.mode).collect();
    assert_eq!(
        modes,
        [
            PermissionMode::Plan,
            PermissionMode::ReadOnly,
            PermissionMode::Auto
        ]
    );
    assert_eq!(loaded[1].text, "second prompt\nwith a newline");
    assert!(
        loaded.iter().all(|p| !p.held),
        "held is session-life state and is not persisted"
    );

    // Saving replaces the session's rows instead of appending.
    let two = vec![
        queued("q_d", "alpha", PermissionMode::Build),
        queued("q_e", "beta", PermissionMode::Yolo),
    ];
    index.save_session_queue("thr_q1", &two).expect("save two");
    let loaded = index.load_session_queue("thr_q1").expect("load two");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, "q_d");
    assert_eq!(loaded[1].id, "q_e");

    // A second session's queue is independent of the first.
    index
        .save_session_queue(
            "thr_q2",
            &[queued("q_f", "other session", PermissionMode::Plan)],
        )
        .expect("save other session");
    assert_eq!(index.load_session_queue("thr_q1").expect("q1").len(), 2);
    assert_eq!(index.load_session_queue("thr_q2").expect("q2").len(), 1);

    // Deleting a session cascades to its queue rows and leaves the other session intact.
    index.delete_session("thr_q1").expect("delete session");
    assert!(
        index
            .load_session_queue("thr_q1")
            .expect("q1 after delete")
            .is_empty()
    );
    assert_eq!(
        index.load_session_queue("thr_q2").expect("q2 still").len(),
        1
    );
    assert_eq!(
        index.integrity_check().expect("integrity check"),
        "integrity_check: ok"
    );
}
