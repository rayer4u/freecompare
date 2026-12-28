use freecompare_core::{
    diff::{
        three_way::{ConflictResolution, ThreeWaySession, ThreeWayStatus},
        two_way::{
            compute_inline_diff, DiffOptions, DiffStatus, InlineTag, MergeDirection, TwoWaySession,
        },
    },
    folder::{
        apply_folder_item_operation, compare_folders, FolderCompareMode, FolderCompareOptions,
        FolderItemStatus, FolderSyncActionKind,
    },
    EncodingKind, LineEnding, TextBuffer,
};
use std::fs;
use tempfile::tempdir;

#[test]
fn test_buffer_encoding_and_line_endings() {
    let dir = tempdir().unwrap();
    let crlf_path = dir.path().join("win.txt");
    fs::write(&crlf_path, b"alpha\r\nbeta\r\ngamma\r\n").unwrap();

    let mut buf = TextBuffer::from_file(&crlf_path).unwrap();
    assert_eq!(buf.encoding(), EncodingKind::Utf8);
    assert_eq!(buf.line_ending(), LineEnding::CrLf);
    assert_eq!(buf.line_count(), 3);
    assert_eq!(buf.line_text(1).as_deref(), Some("beta"));

    buf.edit_line(1, "BETA_MODIFIED".to_string()).unwrap();
    assert!(buf.is_dirty());
    assert!(buf.can_undo());

    buf.undo();
    assert_eq!(buf.line_text(1).as_deref(), Some("beta"));
    buf.redo();
    assert_eq!(buf.line_text(1).as_deref(), Some("BETA_MODIFIED"));

    buf.save(None).unwrap();
    let saved_bytes = fs::read(&crlf_path).unwrap();
    assert_eq!(saved_bytes, b"alpha\r\nBETA_MODIFIED\r\ngamma\r\n");
}

#[test]
fn test_two_way_diff_alignment_and_merge() {
    let left = "line1\nline2_old\nline3_deleted\nline4\n";
    let right = "line1\nline2_new\nline4\nline5_inserted\n";

    let mut session = TwoWaySession::from_strings(left, right, DiffOptions::default());
    let summary = session.summary();

    assert_eq!(summary.left_line_count, 4);
    assert_eq!(summary.right_line_count, 4);
    assert_eq!(summary.hunks.len(), 2);
    assert_eq!(summary.hunks[0].status, DiffStatus::Modified);
    assert_eq!(summary.hunks[1].status, DiffStatus::Inserted);

    // Check viewport slice and inline lexical diff
    let slice = session.get_viewport_slice(0, 10);
    assert_eq!(slice.rows[0].status, DiffStatus::Equal);
    assert_eq!(slice.rows[1].status, DiffStatus::Modified);
    assert!(slice.rows[1]
        .left_inline
        .iter()
        .any(|seg| seg.tag == InlineTag::Delete && seg.text == "line2_old"));
    assert!(slice.rows[1]
        .right_inline
        .iter()
        .any(|seg| seg.tag == InlineTag::Insert && seg.text == "line2_new"));

    // Row 2 in hunk 0 is the deleted line on left, gap on right
    assert_eq!(slice.rows[2].status, DiffStatus::Deleted);
    assert_eq!(slice.rows[2].left_text.as_deref(), Some("line3_deleted"));
    assert_eq!(slice.rows[2].right_text, None);

    // Merge hunk 0 from Left to Right
    let after_merge = session.merge_hunk(0, MergeDirection::LeftToRight).unwrap();
    assert_eq!(after_merge.hunks.len(), 1);
    assert_eq!(after_merge.hunks[0].status, DiffStatus::Inserted);
}

#[test]
fn test_intra_hunk_smart_line_alignment_when_lines_inserted_before_modified_line() {
    // Classic failure case in naive index-based alignment:
    // Left has a single function call that was slightly modified on Right,
    // AND Right also prepended a comment and a logging line inside the same hunk.
    let left = "\
fn process() {
    let result = compute_value(10, false);
}
";
    let right = "\
fn process() {
    // Added explanatory comment at start of block
    tracing::debug!(\"starting compute\");
    let result = compute_value(20, true);
}
";

    let session = TwoWaySession::from_strings(left, right, DiffOptions::default());
    let slice = session.get_viewport_slice(0, 10);

    // Row 0: `fn process() {` -> Equal
    assert_eq!(slice.rows[0].status, DiffStatus::Equal);

    // Row 1 & Row 2: The newly inserted comment and debug log on the right MUST be aligned
    // against Gap (`None`) on the left, NOT paired with `let result = compute_value(...)`!
    assert_eq!(slice.rows[1].status, DiffStatus::Inserted);
    assert_eq!(slice.rows[1].left_text, None);
    assert_eq!(
        slice.rows[1].right_text.as_deref(),
        Some("    // Added explanatory comment at start of block")
    );

    assert_eq!(slice.rows[2].status, DiffStatus::Inserted);
    assert_eq!(slice.rows[2].left_text, None);
    assert_eq!(
        slice.rows[2].right_text.as_deref(),
        Some("    tracing::debug!(\"starting compute\");")
    );

    // Row 3: `let result = compute_value(10, false);` MUST be paired with
    // `let result = compute_value(20, true);` as `Modified`!
    assert_eq!(slice.rows[3].status, DiffStatus::Modified);
    assert_eq!(
        slice.rows[3].left_text.as_deref(),
        Some("    let result = compute_value(10, false);")
    );
    assert_eq!(
        slice.rows[3].right_text.as_deref(),
        Some("    let result = compute_value(20, true);")
    );

    // And inside Row 3, only `10` -> `20` and `false` -> `true` should be marked Delete/Insert,
    // while `let result = compute_value(` remains Equal!
    assert!(slice.rows[3]
        .left_inline
        .iter()
        .any(|s| s.tag == InlineTag::Equal && s.text.contains("let result = compute_value(")));
    assert!(slice.rows[3]
        .left_inline
        .iter()
        .any(|s| s.tag == InlineTag::Delete && s.text == "10"));
    assert!(slice.rows[3]
        .right_inline
        .iter()
        .any(|s| s.tag == InlineTag::Insert && s.text == "20"));
}

#[test]
fn test_function_brace_slider_heuristic_prevents_misaligned_sections() {
    // Classic brace misalignment scenario:
    // A new function ` fn second()` is inserted between `fn first()` and `fn third()`,
    // where all functions end with `}` followed by an empty line.
    // Without slider optimization, diff often splits inside `fn first()`'s closing `}`!
    let left = "\
fn first() {
    do_a();
}

fn third() {
    do_c();
}
";

    let right = "\
fn first() {
    do_a();
}

fn second() {
    do_b();
}

fn third() {
    do_c();
}
";

    let session = TwoWaySession::from_strings(left, right, DiffOptions::default());
    let summary = session.summary();
    assert_eq!(summary.hunks.len(), 1);
    assert_eq!(summary.hunks[0].status, DiffStatus::Inserted);

    // Verify that `fn first()` and its closing `}` remain completely intact (Equal) before the inserted hunk
    let slice = session.get_viewport_slice(0, 20);
    assert_eq!(slice.rows[0].status, DiffStatus::Equal);
    assert_eq!(slice.rows[0].left_text.as_deref(), Some("fn first() {"));
    assert_eq!(slice.rows[1].status, DiffStatus::Equal);
    assert_eq!(slice.rows[1].left_text.as_deref(), Some("    do_a();"));
    assert_eq!(slice.rows[2].status, DiffStatus::Equal);
    assert_eq!(slice.rows[2].left_text.as_deref(), Some("}"));
}

#[test]
fn test_word_aware_inline_diff_avoids_spaghetti_character_fragmentation() {
    // In character-by-character diff, changing `status_code` to `response_state`
    // would match coincidental letters 's', 't', 'a', 'e' as Equal, producing 9 unreadable fragments.
    // With word-aware lexical inline diff, the entire identifier `status_code` is cleanly deleted
    // and `response_state` is cleanly inserted.
    let (left_segs, right_segs) = compute_inline_diff(
        "let status_code = fetch_http_status(url);",
        "let response_state = fetch_http_status(endpoint);",
    );

    assert_eq!(
        left_segs,
        vec![
            freecompare_core::InlineSegment {
                text: "let ".to_string(),
                tag: InlineTag::Equal
            },
            freecompare_core::InlineSegment {
                text: "status_code".to_string(),
                tag: InlineTag::Delete
            },
            freecompare_core::InlineSegment {
                text: " = fetch_http_status(".to_string(),
                tag: InlineTag::Equal
            },
            freecompare_core::InlineSegment {
                text: "url".to_string(),
                tag: InlineTag::Delete
            },
            freecompare_core::InlineSegment {
                text: ");".to_string(),
                tag: InlineTag::Equal
            },
        ]
    );

    assert_eq!(
        right_segs,
        vec![
            freecompare_core::InlineSegment {
                text: "let ".to_string(),
                tag: InlineTag::Equal
            },
            freecompare_core::InlineSegment {
                text: "response_state".to_string(),
                tag: InlineTag::Insert
            },
            freecompare_core::InlineSegment {
                text: " = fetch_http_status(".to_string(),
                tag: InlineTag::Equal
            },
            freecompare_core::InlineSegment {
                text: "endpoint".to_string(),
                tag: InlineTag::Insert
            },
            freecompare_core::InlineSegment {
                text: ");".to_string(),
                tag: InlineTag::Equal
            },
        ]
    );
}

#[test]
fn test_three_way_merge_auto_and_conflict() {
    let base = "a\nb\nc\nd\n";
    let left = "a_left_conflict\nb\nc_left_auto\nd\n";
    let right = "a_right_conflict\nb\nc\nd_right_auto\n";

    let mut session = ThreeWaySession::from_strings(left, base, right);
    let summary = session.summary();

    assert_eq!(summary.unresolved_conflicts, 1);
    assert_eq!(summary.hunks[0].status, ThreeWayStatus::Conflict);

    let resolved = session.resolve_hunk(0, ConflictResolution::UseBothLeftFirst);
    assert_eq!(resolved.unresolved_conflicts, 0);
    assert_eq!(
        resolved.merged_lines,
        vec![
            "a_left_conflict",
            "a_right_conflict",
            "b",
            "c_left_auto",
            "d_right_auto"
        ]
    );
}

#[test]
fn test_folder_compare_and_sync() {
    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();

    fs::write(left_dir.path().join("same.txt"), b"hello").unwrap();
    fs::write(right_dir.path().join("same.txt"), b"hello").unwrap();

    fs::write(left_dir.path().join("diff.txt"), b"v1").unwrap();
    fs::write(right_dir.path().join("diff.txt"), b"v2_longer").unwrap();

    fs::write(left_dir.path().join("left_only.txt"), b"only_in_left").unwrap();

    let opts = FolderCompareOptions {
        mode: FolderCompareMode::ContentHash,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: true,
        max_depth: None,
    };

    let res = compare_folders(left_dir.path(), right_dir.path(), &opts).unwrap();
    assert_eq!(res.stats.total_items, 3);
    assert_eq!(res.stats.equal_items, 1);
    assert_eq!(res.stats.modified_items, 1);
    assert_eq!(res.stats.left_only_items, 1);

    apply_folder_item_operation(
        left_dir.path(),
        right_dir.path(),
        "left_only.txt",
        FolderSyncActionKind::CopyLeftToRight,
    )
    .unwrap();

    let res_after = compare_folders(left_dir.path(), right_dir.path(), &opts).unwrap();
    assert_eq!(res_after.stats.left_only_items, 0);
    assert_eq!(res_after.stats.equal_items, 2);
    assert_eq!(
        res_after
            .entries
            .iter()
            .find(|e| e.name == "diff.txt")
            .unwrap()
            .status,
        FolderItemStatus::Modified
    );
}

#[test]
fn test_folder_compare_non_recursive_and_subfolder_nested() {
    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();

    let sub_left = left_dir.path().join("sub");
    let sub_right = right_dir.path().join("sub");
    fs::create_dir_all(&sub_left).unwrap();
    fs::create_dir_all(&sub_right).unwrap();

    fs::write(left_dir.path().join("root.txt"), b"root_same").unwrap();
    fs::write(right_dir.path().join("root.txt"), b"root_same").unwrap();

    fs::write(sub_left.join("nested.txt"), b"nested_left").unwrap();
    fs::write(sub_right.join("nested.txt"), b"nested_right").unwrap();

    // 1. Non-recursive (default): only compares current level (depth 0)
    let non_rec_opts = FolderCompareOptions {
        mode: FolderCompareMode::ContentHash,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: false,
        max_depth: None,
    };

    let res_top = compare_folders(left_dir.path(), right_dir.path(), &non_rec_opts).unwrap();
    assert_eq!(res_top.entries.len(), 2); // 1 file + 1 directory at depth 0
    let sub_entry = res_top.entries.iter().find(|e| e.name == "sub").unwrap();
    assert!(sub_entry.is_dir);
    assert_eq!(sub_entry.status, FolderItemStatus::Unknown);

    // 2. Nested compare single subfolder
    let sub_res = freecompare_core::folder::compare_subfolder(
        left_dir.path(),
        right_dir.path(),
        "sub",
        &non_rec_opts,
    )
    .unwrap();
    assert_eq!(sub_res.relative_path, "sub");
    assert_eq!(sub_res.status, FolderItemStatus::Modified);
    assert_eq!(sub_res.entries.len(), 1);
    assert_eq!(sub_res.entries[0].name, "nested.txt");
    assert_eq!(sub_res.entries[0].status, FolderItemStatus::Modified);
}

#[test]
fn test_folder_compare_multi_level_lazy_and_recursive_modes() {
    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();

    let deep_l = left_dir.path().join("level1/level2/level3");
    let deep_r = right_dir.path().join("level1/level2/level3");
    fs::create_dir_all(&deep_l).unwrap();
    fs::create_dir_all(&deep_r).unwrap();

    fs::write(deep_l.join("leaf.txt"), b"leaf_left_short").unwrap();
    fs::write(deep_r.join("leaf.txt"), b"leaf_right_longer_content").unwrap();

    let mut opts = FolderCompareOptions {
        mode: FolderCompareMode::FastMetadata,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: false,
        max_depth: None,
    };

    // 1. Initial compare: only level1 is returned, level2 is not loaded yet
    let initial = compare_folders(left_dir.path(), right_dir.path(), &opts).unwrap();
    assert_eq!(initial.entries.len(), 1);
    assert_eq!(initial.entries[0].relative_path, "level1");
    assert_eq!(initial.entries[0].status, FolderItemStatus::Unknown);

    // 2. On-demand expanding level1: returns level1/level2 (as Unknown) without recursing to leaf
    let sub1 = freecompare_core::folder::compare_subfolder(
        left_dir.path(),
        right_dir.path(),
        "level1",
        &opts,
    )
    .unwrap();
    assert_eq!(sub1.entries.len(), 1);
    assert_eq!(sub1.entries[0].relative_path, "level1/level2");
    assert!(sub1.entries[0].is_dir);
    assert_eq!(sub1.entries[0].status, FolderItemStatus::Unknown);

    // 3. Full recursive scan: all descendants are loaded
    opts.recursive = true;
    let full = compare_folders(left_dir.path(), right_dir.path(), &opts).unwrap();
    assert_eq!(full.entries.len(), 4); // level1, level1/level2, level1/level2/level3, leaf.txt
    let leaf = full.entries.iter().find(|e| e.name == "leaf.txt").unwrap();
    assert_eq!(leaf.relative_path, "level1/level2/level3/leaf.txt");
    assert_eq!(leaf.status, FolderItemStatus::Modified);
}

#[test]
fn test_cr_line_ending_and_encodings_roundtrip_two_way_and_three_way() {
    let dir = tempdir().unwrap();

    // 1. Classic CR (`\r`) line endings + UTF-8 BOM in TextBuffer
    let cr_path = dir.path().join("legacy_cr.txt");
    let mut cr_bom_bytes = vec![0xEF, 0xBB, 0xBF];
    cr_bom_bytes.extend_from_slice(b"first\rsecond\rthird\r");
    fs::write(&cr_path, &cr_bom_bytes).unwrap();

    let mut buf = TextBuffer::from_file(&cr_path).unwrap();
    assert_eq!(buf.encoding(), EncodingKind::Utf8Bom);
    assert_eq!(buf.line_ending(), LineEnding::Cr);
    assert_eq!(buf.line_count(), 3);
    buf.edit_line(1, "SECOND_EDITED".to_string()).unwrap();
    buf.save(None).unwrap();

    let saved_cr = fs::read(&cr_path).unwrap();
    let mut expected_cr = vec![0xEF, 0xBB, 0xBF];
    expected_cr.extend_from_slice(b"first\rSECOND_EDITED\rthird\r");
    assert_eq!(saved_cr, expected_cr);

    // 2. ThreeWaySession preserves GB18030 + CRLF on save_merged
    let base_p = dir.path().join("base_gbk.txt");
    let left_p = dir.path().join("left_gbk.txt");
    let right_p = dir.path().join("right_gbk.txt");
    let out_p = dir.path().join("sub_out").join("merged_gbk.txt");

    let encode_gbk_crlf = |s: &str| {
        let crlf = s.replace('\n', "\r\n");
        freecompare_core::encode_string(&crlf, EncodingKind::Gb18030)
    };
    fs::write(&base_p, encode_gbk_crlf("标题\n内容A\n内容B\n")).unwrap();
    fs::write(&left_p, encode_gbk_crlf("标题\n内容A_左改\n内容B\n")).unwrap();
    fs::write(&right_p, encode_gbk_crlf("标题\n内容A\n内容B_右改\n")).unwrap();

    let session = ThreeWaySession::from_files(&left_p, &base_p, &right_p, Some(out_p.clone())).unwrap();
    assert_eq!(session.summary().unresolved_conflicts, 0);
    session.save_merged(None).unwrap();

    let merged_bytes = fs::read(&out_p).unwrap();
    let expected_merged = encode_gbk_crlf("标题\n内容A_左改\n内容B_右改\n");
    assert_eq!(merged_bytes, expected_merged);

    // 3. ThreeWaySession preserves UTF-16 LE + CR on save_merged
    let u16_base = dir.path().join("base_u16.txt");
    let u16_left = dir.path().join("left_u16.txt");
    let u16_right = dir.path().join("right_u16.txt");
    let u16_out = dir.path().join("merged_u16.txt");

    fs::write(
        &u16_base,
        freecompare_core::encode_string("a\rb\rc\r", EncodingKind::Utf16Le),
    )
    .unwrap();
    fs::write(
        &u16_left,
        freecompare_core::encode_string("a_L\rb\rc\r", EncodingKind::Utf16Le),
    )
    .unwrap();
    fs::write(
        &u16_right,
        freecompare_core::encode_string("a\rb\rc_R\r", EncodingKind::Utf16Le),
    )
    .unwrap();

    let u16_session =
        ThreeWaySession::from_files(&u16_left, &u16_base, &u16_right, Some(u16_out.clone())).unwrap();
    u16_session.save_merged(None).unwrap();
    let saved_u16 = fs::read(&u16_out).unwrap();
    assert_eq!(
        saved_u16,
        freecompare_core::encode_string("a_L\rb\rc_R\r", EncodingKind::Utf16Le)
    );
}

#[test]
fn test_folder_compare_streaming_blake3_and_parallel_hashing() {
    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();

    // Create multiple files including large (>256 KiB) payloads to exercise streaming BLAKE3 + rayon
    for idx in 0..12 {
        let name = format!("blob_{idx:02}.bin");
        let mut payload = vec![(idx as u8).wrapping_mul(17); 256 * 1024 + idx * 137];
        fs::write(left_dir.path().join(&name), &payload).unwrap();
        if idx % 3 == 0 {
            // Same size, single byte changed near the tail (tests full streaming hash, not head-only!)
            let last = payload.len() - 1;
            payload[last] ^= 0xFF;
        }
        fs::write(right_dir.path().join(&name), &payload).unwrap();
    }

    let opts = FolderCompareOptions {
        mode: FolderCompareMode::ContentHash,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: false,
        max_depth: None,
    };

    let res = compare_folders(left_dir.path(), right_dir.path(), &opts).unwrap();
    assert_eq!(res.stats.total_items, 12);
    assert_eq!(res.stats.modified_items, 4); // idx 0, 3, 6, 9
    assert_eq!(res.stats.equal_items, 8);
    // Verify deterministic sorted order
    let names: Vec<&str> = res.entries.iter().map(|e| e.name.as_str()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
}

#[test]
fn test_folder_compare_cancel_progress_and_truncated() {
    use freecompare_core::folder::compare_folders_with_control;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };

    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();
    fs::create_dir_all(left_dir.path().join("sub")).unwrap();
    fs::create_dir_all(right_dir.path().join("sub")).unwrap();
    fs::write(left_dir.path().join("sub/a.txt"), "hello").unwrap();
    fs::write(right_dir.path().join("sub/a.txt"), "hello").unwrap();

    let opts = FolderCompareOptions {
        mode: FolderCompareMode::FastMetadata,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: true,
        max_depth: None,
    };

    // 1. Pre-set cancel flag immediately aborts with SCAN_CANCELLED
    let cancel_true = AtomicBool::new(true);
    let err = compare_folders_with_control(
        left_dir.path(),
        right_dir.path(),
        &opts,
        Some(&cancel_true),
        None,
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(err.to_string(), "SCAN_CANCELLED");

    // 2. Progress callback is invoked and truncated is false for small dirs
    let cancel_false = AtomicBool::new(false);
    let progress_events: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let cb = |dirs: usize, items: usize| {
        progress_events.lock().unwrap().push((dirs, items));
    };
    let res = compare_folders_with_control(
        left_dir.path(),
        right_dir.path(),
        &opts,
        Some(&cancel_false),
        Some(&cb),
    )
    .unwrap();
    assert!(!res.truncated);
    assert!(!progress_events.lock().unwrap().is_empty());

    // 3. Cancel mid-scan via progress callback
    let cancel_mid = AtomicBool::new(false);
    let cb_cancel = |_dirs: usize, _items: usize| {
        cancel_mid.store(true, Ordering::Relaxed);
    };
    let mid_err = compare_folders_with_control(
        left_dir.path(),
        right_dir.path(),
        &opts,
        Some(&cancel_mid),
        Some(&cb_cancel),
    )
    .unwrap_err();
    assert_eq!(mid_err.to_string(), "SCAN_CANCELLED");

    // 4. Truncated flag becomes true when exceeding 30,000 entries
    let big_left = tempdir().unwrap();
    let big_right = tempdir().unwrap();
    for i in 0..30005 {
        let name = format!("f_{i:05}");
        fs::write(big_left.path().join(&name), b"").unwrap();
    }
    let big_res = compare_folders(big_left.path(), big_right.path(), &opts).unwrap();
    assert_eq!(big_res.entries.len(), 30000);
    assert!(big_res.truncated);
}

#[test]
fn test_compare_subfolder_ignores_unknown_child_dirs() {
    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();

    fs::create_dir_all(left_dir.path().join("parent/nested")).unwrap();
    fs::create_dir_all(right_dir.path().join("parent/nested")).unwrap();
    fs::write(left_dir.path().join("parent/same.txt"), "ok").unwrap();
    fs::write(right_dir.path().join("parent/same.txt"), "ok").unwrap();
    fs::write(left_dir.path().join("parent/nested/inner.txt"), "inner").unwrap();
    fs::write(right_dir.path().join("parent/nested/inner.txt"), "inner").unwrap();

    let opts = FolderCompareOptions {
        mode: FolderCompareMode::ContentHash,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: false,
        max_depth: None,
    };

    let sub = freecompare_core::folder::compare_subfolder(
        left_dir.path(),
        right_dir.path(),
        "parent",
        &opts,
    )
    .unwrap();
    let nested_entry = sub.entries.iter().find(|e| e.name == "nested").unwrap();
    assert_eq!(nested_entry.status, FolderItemStatus::Unknown);
    assert_eq!(sub.status, FolderItemStatus::Equal);
}

#[test]
fn test_compare_subfolder_cancel_and_progress() {
    use freecompare_core::folder::compare_subfolder_with_control;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    };

    let left_dir = tempdir().unwrap();
    let right_dir = tempdir().unwrap();
    fs::create_dir_all(left_dir.path().join("parent/child")).unwrap();
    fs::create_dir_all(right_dir.path().join("parent/child")).unwrap();
    fs::write(left_dir.path().join("parent/child/a.txt"), "hello").unwrap();
    fs::write(right_dir.path().join("parent/child/a.txt"), "hello").unwrap();

    let opts = FolderCompareOptions {
        mode: FolderCompareMode::FastMetadata,
        ignore_case_names: false,
        exclude_globs: vec![],
        recursive: true,
        max_depth: None,
    };

    // 1. Pre-set cancel flag immediately aborts with SCAN_CANCELLED
    let cancel_true = AtomicBool::new(true);
    let err = compare_subfolder_with_control(
        left_dir.path(),
        right_dir.path(),
        "parent",
        &opts,
        Some(&cancel_true),
        None,
    )
    .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(err.to_string(), "SCAN_CANCELLED");

    // 2. Progress callback is invoked and returns expected subtree entries
    let cancel_false = AtomicBool::new(false);
    let progress_events: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let cb = |dirs: usize, items: usize| {
        progress_events.lock().unwrap().push((dirs, items));
    };
    let res = compare_subfolder_with_control(
        left_dir.path(),
        right_dir.path(),
        "parent",
        &opts,
        Some(&cancel_false),
        Some(&cb),
    )
    .unwrap();
    assert_eq!(res.relative_path, "parent");
    assert!(!res.entries.is_empty());
    assert!(!progress_events.lock().unwrap().is_empty());

    // 3. Cancel mid-scan via progress callback
    let cancel_mid = AtomicBool::new(false);
    let cb_cancel = |_dirs: usize, _items: usize| {
        cancel_mid.store(true, Ordering::Relaxed);
    };
    let mid_err = compare_subfolder_with_control(
        left_dir.path(),
        right_dir.path(),
        "parent",
        &opts,
        Some(&cancel_mid),
        Some(&cb_cancel),
    )
    .unwrap_err();
    assert_eq!(mid_err.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(mid_err.to_string(), "SCAN_CANCELLED");
}

#[test]
fn test_two_way_from_files_supports_empty_side_for_added_or_deleted_files() {
    let dir = tempdir().unwrap();
    let java_file = dir.path().join("Example.java");
    fs::write(&java_file, "class Example {\n  int x = 1;\n}\n").unwrap();

    // left_only (deleted file in right)
    let left_only = TwoWaySession::from_files(
        &java_file,
        std::path::Path::new(""),
        DiffOptions::default(),
    )
        .expect("from_files should treat empty right path as empty buffer");
    let left_summary = left_only.summary();
    assert_eq!(left_summary.left_line_count, 3);
    assert_eq!(left_summary.right_line_count, 0);
    assert_eq!(left_summary.stats.deleted_hunks, 1);
    assert_eq!(left_only.syntax_ext.as_deref(), Some("java"));

    // right_only (added file in right)
    let right_only = TwoWaySession::from_files(
        std::path::Path::new(""),
        &java_file,
        DiffOptions::default(),
    )
        .expect("from_files should treat empty left path as empty buffer");
    let right_summary = right_only.summary();
    assert_eq!(right_summary.left_line_count, 0);
    assert_eq!(right_summary.right_line_count, 3);
    assert_eq!(right_summary.stats.inserted_hunks, 1);
    assert_eq!(right_only.syntax_ext.as_deref(), Some("java"));
}
