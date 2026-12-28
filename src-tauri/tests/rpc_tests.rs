use freecompare_app_lib::AppBackend;
use freecompare_core::SessionKind;
use serde_json::json;
use std::fs;
use tempfile::tempdir;

#[test]
fn test_bcompare_cli_folder_launch_and_rpc_flow() {
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();

    fs::write(dir_a.path().join("config.toml"), "port = 8080\nhost = '127.0.0.1'\n").unwrap();
    fs::write(dir_b.path().join("config.toml"), "port = 9090\nhost = '127.0.0.1'\n").unwrap();
    fs::write(dir_a.path().join("only_a.txt"), "hello").unwrap();

    // Simulate `bcompare dir_a/ dir_b/`
    let backend = AppBackend::new();
    let launch = backend
        .configure_startup_paths(&[dir_a.path().to_path_buf(), dir_b.path().to_path_buf()])
        .unwrap();

    assert_eq!(launch.kind, Some(SessionKind::FolderCompare));

    // UI queries `get_startup_session` on mount
    let startup_val = backend.dispatch_rpc("get_startup_session", &json!({})).unwrap();
    assert_eq!(startup_val["kind"], "folder_compare");

    // UI scans the two folders via `scan_folder_diff`
    let scan_val = backend
        .dispatch_rpc(
            "scan_folder_diff",
            &json!({
                "left_dir": launch.left_path,
                "right_dir": launch.right_path,
                "options": {
                    "mode": "content_hash",
                    "ignore_case_names": false,
                    "exclude_globs": []
                }
            }),
        )
        .unwrap();

    assert_eq!(scan_val["stats"]["total_items"], 2);
    assert_eq!(scan_val["stats"]["modified_items"], 1);
    assert_eq!(scan_val["stats"]["left_only_items"], 1);

    // User double-clicks `config.toml` in Folder View to open 2-Way Text Diff Tab
    let left_file = dir_a.path().join("config.toml");
    let right_file = dir_b.path().join("config.toml");
    let open_val = backend
        .dispatch_rpc(
            "open_two_way_files",
            &json!({
                "left_path": left_file.to_string_lossy(),
                "right_path": right_file.to_string_lossy(),
                "options": {
                    "ignore_whitespace": false,
                    "ignore_case": false,
                    "show_only_diffs": false,
                    "context_lines": 3
                },
                "initial_row_count": 50
            }),
        )
        .unwrap();

    let session_id = open_val["session_id"].as_str().unwrap();
    assert_eq!(open_val["summary"]["hunks"].as_array().unwrap().len(), 1);

    // User merges hunk 0 from Left to Right and saves right file to disk
    backend
        .dispatch_rpc(
            "merge_two_way_hunk",
            &json!({
                "session_id": session_id,
                "hunk_id": 0,
                "direction": "left_to_right",
                "viewport_start": 0,
                "viewport_count": 50
            }),
        )
        .unwrap();

    backend
        .dispatch_rpc(
            "save_two_way_side",
            &json!({
                "session_id": session_id,
                "is_left": false
            }),
        )
        .unwrap();

    let saved_right = fs::read_to_string(&right_file).unwrap();
    assert_eq!(saved_right, "port = 8080\nhost = '127.0.0.1'\n");

    // Verify local filesystem browser (`list_local_dir`) returns entries for FileBrowserModal
    let fs_list = backend
        .dispatch_rpc(
            "list_local_dir",
            &json!({ "dir_path": dir_a.path().to_string_lossy() }),
        )
        .unwrap();
    let entries = fs_list["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    // Verify `-qc` / `-quickcompare` BC standard exit codes
    let inv_qc_same = freecompare_core::CliInvocation::parse([
        "-qc",
        left_file.to_str().unwrap(),
        right_file.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        backend.execute_quick_compare(&inv_qc_same),
        freecompare_core::exit_codes::BINARY_SAME
    );

    // Verify `get_user_preferences` and `update_user_preferences` persistence RPC (including window geometry & typography)
    let updated_prefs = backend
        .dispatch_rpc(
            "update_user_preferences",
            &json!({
                "theme": "light",
                "language": "en-US",
                "ignore_whitespace": true,
                "text_row_filter": "diffs",
                "window_width": 1680,
                "window_height": 1020,
                "window_x": 1920,
                "window_y": 40,
                "window_maximized": false,
                "editor_font_size": 15,
                "show_whitespace_glyphs": true,
                "show_line_inspector": false
            }),
        )
        .unwrap();
    assert_eq!(updated_prefs["theme"], "light");
    assert_eq!(updated_prefs["language"], "en-US");
    assert_eq!(updated_prefs["ignore_whitespace"], true);
    assert_eq!(updated_prefs["text_row_filter"], "diffs");
    assert_eq!(updated_prefs["window_width"], 1680);
    assert_eq!(updated_prefs["window_height"], 1020);
    assert_eq!(updated_prefs["window_x"], 1920);
    assert_eq!(updated_prefs["window_y"], 40);
    assert_eq!(updated_prefs["editor_font_size"], 15);
    assert_eq!(updated_prefs["show_whitespace_glyphs"], true);
    assert_eq!(updated_prefs["show_line_inspector"], false);
}

#[test]
fn test_git_builtin_bc_difftool_and_mergetool_drop_in_replacement() {
    let dir = tempdir().unwrap();
    let local_file = dir.path().join("app_LOCAL.rs");
    let remote_file = dir.path().join("app_REMOTE.rs");
    let base_file = dir.path().join("app_BASE.rs");
    let merged_file = dir.path().join("app.rs");

    fs::write(
        &base_file,
        "fn main() {\n    let port = 8000;\n    let mode = \"dev\";\n}\n",
    )
    .unwrap();
    // LOCAL modified line 2 (`port = 8080`)
    fs::write(
        &local_file,
        "fn main() {\n    let port = 8080;\n    let mode = \"dev\";\n}\n",
    )
    .unwrap();
    // REMOTE modified line 3 (`mode = "prod"`)
    fs::write(
        &remote_file,
        "fn main() {\n    let port = 8000;\n    let mode = \"prod\";\n}\n",
    )
    .unwrap();
    // MERGED initially contains Git conflict markers
    fs::write(&merged_file, "<<<<<<< HEAD\n=======\n>>>>>>> branch\n").unwrap();

    // 1. Simulate Git's built-in `mergetools/bc` invocation:
    // `"$merge_tool_path" "$LOCAL" "$REMOTE" "$BASE" -mergeoutput="$MERGED"`
    let bc_mergetool_args = [
        local_file.to_str().unwrap(),
        remote_file.to_str().unwrap(),
        base_file.to_str().unwrap(),
        &format!("-mergeoutput={}", merged_file.to_str().unwrap()),
    ];
    let inv = freecompare_core::CliInvocation::parse(bc_mergetool_args).unwrap();
    let backend = AppBackend::new();
    let launch = backend.configure_from_cli(&inv).unwrap();

    assert_eq!(launch.kind, Some(SessionKind::ThreeWayMerge));
    assert_eq!(
        launch.output_path.as_deref(),
        Some(merged_file.canonicalize().unwrap().to_str().unwrap())
    );
    // Before user saves, exit_code defaults to 1 (MERGE_CONFLICT_OR_ABORTED) so closing window aborts git mergetool
    assert_eq!(
        backend
            .exit_code
            .load(std::sync::atomic::Ordering::SeqCst),
        freecompare_core::exit_codes::MERGE_CONFLICT_OR_ABORTED
    );

    // Save merged output via RPC (simulating clicking "Save / Complete Merge")
    let sid = launch.session_id.as_deref().unwrap();
    backend
        .dispatch_rpc(
            "save_three_way_merged",
            &json!({
                "session_id": sid,
                "target_path": launch.output_path,
            }),
        )
        .unwrap();

    // Exit code automatically flips to 0 (`SAME` / success for `mergetool.bc.trustExitCode = true`)
    assert_eq!(
        backend
            .exit_code
            .load(std::sync::atomic::Ordering::SeqCst),
        freecompare_core::exit_codes::SAME
    );
    let final_merged = fs::read_to_string(&merged_file).unwrap();
    assert_eq!(
        final_merged,
        "fn main() {\n    let port = 8080;\n    let mode = \"prod\";\n}\n"
    );

    // 2. Verify `git difftool --dir-diff` symlink handling in folder comparison
    #[cfg(unix)]
    {
        let left_dir = dir.path().join("git_left");
        let right_dir = dir.path().join("git_right");
        let worktree_dir = dir.path().join("worktree");
        fs::create_dir_all(&left_dir).unwrap();
        fs::create_dir_all(&right_dir).unwrap();
        fs::create_dir_all(&worktree_dir).unwrap();

        let real_worktree_file = worktree_dir.join("lib.rs");
        fs::write(&real_worktree_file, "pub fn v() -> u32 { 2 }\n").unwrap();
        fs::write(left_dir.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        // Git `--dir-diff` creates a symlink in `$REMOTE/lib.rs` -> `worktree/lib.rs`
        std::os::unix::fs::symlink(&real_worktree_file, right_dir.join("lib.rs")).unwrap();

        let scan_res = backend
            .dispatch_rpc(
                "scan_folder_diff",
                &json!({
                    "left_dir": left_dir.to_string_lossy(),
                    "right_dir": right_dir.to_string_lossy(),
                    "options": {
                        "mode": "content_hash",
                        "ignore_case_names": false,
                        "exclude_globs": []
                    }
                }),
            )
            .unwrap();
        assert_eq!(scan_res["stats"]["total_items"], 1);
        assert_eq!(scan_res["stats"]["modified_items"], 1);
        let entry = &scan_res["entries"].as_array().unwrap()[0];
        assert!(entry["right_size"].as_u64().unwrap() > 0);
    }
}

#[test]
fn test_read_text_file_and_expand_path() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("sample.txt");
    fs::write(&file_path, "line 1\nline 2\r\nline 3\n").unwrap();

    let backend = AppBackend::new();
    let res = backend
        .dispatch_rpc(
            "read_text_file",
            &json!({
                "path": file_path.to_string_lossy()
            }),
        )
        .unwrap();

    assert_eq!(res["line_count"], 3);
    assert_eq!(res["content"], "line 1\nline 2\nline 3\n");
    assert_eq!(res["encoding"], "UTF-8");

    // Verify expand_path works with ~
    let expanded = freecompare_core::expand_path("~/");
    assert!(expanded.is_absolute());
}

#[test]
fn test_get_app_info_returns_version_hash_and_binary_path() {
    let backend = AppBackend::new();
    let res = backend.dispatch_rpc("get_app_info", &json!({})).unwrap();

    assert_eq!(res["name"], "FreeCompare");
    assert!(!res["version"].as_str().unwrap().is_empty());
    assert!(!res["git_hash"].as_str().unwrap().is_empty());
    assert!(!res["git_hash_short"].as_str().unwrap().is_empty());
    assert!(!res["binary_path"].as_str().unwrap().is_empty());
    assert!(!res["target_triple"].as_str().unwrap().is_empty());
    assert!(res["build_profile"] == "debug" || res["build_profile"] == "release");

    let direct_info = freecompare_app_lib::get_app_info();
    assert_eq!(direct_info.name, "FreeCompare");
    assert_eq!(direct_info.version, res["version"].as_str().unwrap());
    assert_eq!(direct_info.git_hash, res["git_hash"].as_str().unwrap());
}

#[test]
fn test_git_difftool_two_way_text_launch_and_rpc_lifecycle() {
    let dir = tempdir().unwrap();
    let head_blob = dir.path().join("git-blob-HEAD-App.tsx");
    let worktree_file = dir.path().join("App.tsx");

    fs::write(
        &head_blob,
        "import { Component } from 'solid-js';\nexport const App: Component = () => <div>v1</div>;\n",
    )
    .unwrap();
    fs::write(
        &worktree_file,
        "import { Component } from 'solid-js';\nexport const App: Component = () => <div>v2-modified</div>;\n",
    )
    .unwrap();

    // 1. Simulate exact Git difftool invocation:
    // `fcompare -ro1 -title1="$LOCAL (HEAD)" -title2="$REMOTE (Working Tree)" "$LOCAL" "$REMOTE"`
    let args = [
        "-ro1",
        "-title1=App.tsx (HEAD)",
        "-title2=App.tsx (Working Tree)",
        head_blob.to_str().unwrap(),
        worktree_file.to_str().unwrap(),
    ];
    let inv = freecompare_core::CliInvocation::parse(args).unwrap();
    let backend = AppBackend::new();
    let launch = backend.configure_from_cli(&inv).unwrap();

    assert_eq!(launch.kind, Some(SessionKind::TwoWayText));
    assert_eq!(launch.readonly, [true, false, false]);
    assert_eq!(
        launch.titles[0].as_deref(),
        Some("App.tsx (HEAD)")
    );
    assert_eq!(
        launch.titles[1].as_deref(),
        Some("App.tsx (Working Tree)")
    );

    // 2. UI onMount calls `get_startup_session`
    let startup_val = backend.dispatch_rpc("get_startup_session", &json!({})).unwrap();
    assert_eq!(startup_val["kind"], "two_way_text");
    assert_eq!(startup_val["readonly"][0], true);
    assert_eq!(startup_val["readonly"][1], false);
    assert_eq!(startup_val["titles"][0], "App.tsx (HEAD)");
    assert_eq!(startup_val["titles"][1], "App.tsx (Working Tree)");

    // 3. UI loads the two files via `open_two_way_files`
    let open_val = backend
        .dispatch_rpc(
            "open_two_way_files",
            &json!({
                "left_path": head_blob.to_string_lossy(),
                "right_path": worktree_file.to_string_lossy(),
                "options": {
                    "ignore_whitespace": false,
                    "ignore_case": false,
                    "show_only_diffs": false,
                    "context_lines": 3
                },
                "initial_row_count": 50
            }),
        )
        .unwrap();

    let sid = open_val["session_id"].as_str().unwrap();
    let hunks = open_val["summary"]["hunks"].as_array().unwrap();
    assert_eq!(hunks.len(), 1);

    // 4. Merging from Right to Left (into the read-only HEAD blob) should be blocked by UI contract,
    // while merging Left to Right should succeed and update working tree.
    let merge_res = backend
        .dispatch_rpc(
            "merge_two_way_hunk",
            &json!({
                "session_id": sid,
                "hunk_id": 0,
                "direction": "left_to_right",
                "viewport_start": 0,
                "viewport_count": 50
            }),
        )
        .unwrap();
    assert_eq!(merge_res["summary"]["stats"]["modified_hunks"], 0);

    // Save Right side (worktree)
    backend
        .dispatch_rpc(
            "save_two_way_side",
            &json!({
                "session_id": sid,
                "is_left": false
            }),
        )
        .unwrap();

    let updated_worktree = fs::read_to_string(&worktree_file).unwrap();
    assert_eq!(
        updated_worktree,
        "import { Component } from 'solid-js';\nexport const App: Component = () => <div>v1</div>;\n"
    );

    // 5. Review Mode approve and reject exit codes contract
    backend
        .dispatch_rpc("set_process_exit_code", &json!({ "code": 0 }))
        .unwrap();
    assert_eq!(
        backend.exit_code.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    backend
        .dispatch_rpc("set_process_exit_code", &json!({ "code": 1 }))
        .unwrap();
    assert_eq!(
        backend.exit_code.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[test]
fn test_write_text_file_preserves_encoding_and_line_endings_and_expand_path_rpcs() {
    let dir = tempdir().unwrap();
    let backend = AppBackend::new();

    // 1. Existing GB18030 + CRLF file: `read_text_file` reports encoding & line_ending,
    //    and `write_text_file` with LF-normalized UI payload preserves GB18030 + CRLF on disk!
    let gbk_crlf_path = dir.path().join("gbk_crlf.txt");
    let orig_gbk_crlf = freecompare_core::encode_string(
        "第一行\r\n第二行\r\n",
        freecompare_core::EncodingKind::Gb18030,
    );
    fs::write(&gbk_crlf_path, &orig_gbk_crlf).unwrap();

    let read_res = backend
        .dispatch_rpc(
            "read_text_file",
            &json!({ "path": gbk_crlf_path.to_string_lossy() }),
        )
        .unwrap();
    assert_eq!(read_res["encoding"], "GB18030 / GBK");
    assert_eq!(read_res["line_ending"], "CRLF (Windows)");
    assert_eq!(read_res["content"], "第一行\n第二行\n");

    backend
        .dispatch_rpc(
            "write_text_file",
            &json!({
                "path": gbk_crlf_path.to_string_lossy(),
                "content": "第一行\n第二行_已编辑\n"
            }),
        )
        .unwrap();
    assert_eq!(
        fs::read(&gbk_crlf_path).unwrap(),
        freecompare_core::encode_string(
            "第一行\r\n第二行_已编辑\r\n",
            freecompare_core::EncodingKind::Gb18030,
        )
    );

    // 2. Existing UTF-16 LE + CR file preserved through `read_text_file` + `write_text_file`
    let u16_cr_path = dir.path().join("u16_cr.txt");
    fs::write(
        &u16_cr_path,
        freecompare_core::encode_string("alpha\rbeta\r", freecompare_core::EncodingKind::Utf16Le),
    )
    .unwrap();
    let u16_read = backend
        .dispatch_rpc(
            "read_text_file",
            &json!({ "path": u16_cr_path.to_string_lossy() }),
        )
        .unwrap();
    assert_eq!(u16_read["encoding"], "UTF-16 LE");
    assert_eq!(u16_read["line_ending"], "CR");

    backend
        .dispatch_rpc(
            "write_text_file",
            &json!({
                "path": u16_cr_path.to_string_lossy(),
                "content": "alpha\nbeta_2\n"
            }),
        )
        .unwrap();
    assert_eq!(
        fs::read(&u16_cr_path).unwrap(),
        freecompare_core::encode_string("alpha\rbeta_2\r", freecompare_core::EncodingKind::Utf16Le)
    );

    // 3. `list_local_dir` expands `~` when HOME is available
    if std::env::var("HOME").is_ok() {
        let home_list = backend
            .dispatch_rpc("list_local_dir", &json!({ "dir_path": "~" }))
            .unwrap();
        assert_eq!(
            home_list["current_dir"].as_str().unwrap(),
            freecompare_core::expand_path("~").to_string_lossy().as_ref()
        );
    }

    // 4. `open_three_way_files` + `save_three_way_merged` with relative path & UTF-8 BOM + CRLF preservation
    let base_p = dir.path().join("base.txt");
    let left_p = dir.path().join("left.txt");
    let right_p = dir.path().join("right.txt");
    let out_p = dir.path().join("merged_bom.txt");
    let bom_crlf = |s: &str| {
        freecompare_core::encode_string(
            &s.replace('\n', "\r\n"),
            freecompare_core::EncodingKind::Utf8Bom,
        )
    };
    fs::write(&base_p, bom_crlf("line1\nline2\nline3\n")).unwrap();
    fs::write(&left_p, bom_crlf("line1_L\nline2\nline3\n")).unwrap();
    fs::write(&right_p, bom_crlf("line1\nline2\nline3_R\n")).unwrap();

    let open_3w = backend
        .dispatch_rpc(
            "open_three_way_files",
            &json!({
                "left_path": left_p.to_string_lossy(),
                "base_path": base_p.to_string_lossy(),
                "right_path": right_p.to_string_lossy(),
                "output_path": out_p.to_string_lossy(),
                "initial_row_count": 50
            }),
        )
        .unwrap();
    let sid = open_3w["session_id"].as_str().unwrap();
    backend
        .dispatch_rpc(
            "save_three_way_merged",
            &json!({ "session_id": sid, "target_path": "" }),
        )
        .unwrap();
    assert_eq!(fs::read(&out_p).unwrap(), bom_crlf("line1_L\nline2\nline3_R\n"));
}

#[test]
fn test_sftp_rpcs_ssh_config_and_validation() {
    let backend = AppBackend::new();

    // `list_ssh_config_hosts` returns `{ "hosts": [...] }`
    let hosts_res = backend
        .dispatch_rpc("list_ssh_config_hosts", &json!({}))
        .unwrap();
    assert!(hosts_res["hosts"].is_array());

    // `test_sftp_connection` without host returns descriptive error
    let missing_host = backend.dispatch_rpc("test_sftp_connection", &json!({}));
    assert!(missing_host.is_err());

    // `list_local_dir` with invalid `sftp://` URI routes to SFTP and fails cleanly without touching local FS
    let invalid_sftp = backend.dispatch_rpc(
        "list_local_dir",
        &json!({ "dir_path": "sftp://" }),
    );
    assert!(invalid_sftp.is_err());
}

fn make_test_docx_bytes(paragraph: &str) -> Vec<u8> {
    use std::io::{Cursor, Write};
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>{paragraph}</w:t></w:r></w:p></w:body></w:document>"#
        );
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf.into_inner()
}

#[test]
fn test_office_readonly_rpcs_and_write_protection() {
    let dir = tempdir().unwrap();
    let docx_left = dir.path().join("left.docx");
    let docx_right = dir.path().join("right.docx");
    let txt_right = dir.path().join("plain.txt");
    let doc_legacy = dir.path().join("old.doc");
    let disguised_zip = dir.path().join("binary_container.dat");
    let disguised_ole = dir.path().join("ole_container.dat");

    fs::write(&docx_left, make_test_docx_bytes("Alpha Docx Content")).unwrap();
    fs::write(&docx_right, make_test_docx_bytes("Beta Docx Content")).unwrap();
    fs::write(&txt_right, "Plain text content\n").unwrap();
    fs::write(&doc_legacy, freecompare_core::office::OLE2_MAGIC).unwrap();
    fs::write(&disguised_zip, freecompare_core::office::ZIP_MAGIC).unwrap();
    fs::write(&disguised_ole, freecompare_core::office::OLE2_MAGIC).unwrap();

    let backend = AppBackend::new();

    // 1. `read_text_file` returns readonly=true & doc_info for .docx, readonly=false & null for .txt
    let read_docx = backend
        .dispatch_rpc(
            "read_text_file",
            &json!({ "path": docx_left.to_string_lossy() }),
        )
        .unwrap();
    assert_eq!(read_docx["readonly"], true);
    assert_eq!(read_docx["doc_info"], "DOCX · 只读");
    assert!(read_docx["content"]
        .as_str()
        .unwrap()
        .contains("Alpha Docx Content"));

    let read_txt = backend
        .dispatch_rpc(
            "read_text_file",
            &json!({ "path": txt_right.to_string_lossy() }),
        )
        .unwrap();
    assert_eq!(read_txt["readonly"], false);
    assert!(read_txt["doc_info"].is_null());

    // 2. `open_two_way_files` returns per-side readonly & doc_info (including mixed docx vs txt)
    let open_mixed = backend
        .dispatch_rpc(
            "open_two_way_files",
            &json!({
                "left_path": docx_left.to_string_lossy(),
                "right_path": txt_right.to_string_lossy(),
                "options": {
                    "ignore_whitespace": false,
                    "ignore_case": false,
                    "show_only_diffs": false,
                    "context_lines": 3
                },
                "initial_row_count": 50
            }),
        )
        .unwrap();
    assert_eq!(open_mixed["left_readonly"], true);
    assert_eq!(open_mixed["right_readonly"], false);
    assert_eq!(open_mixed["left_doc_info"], "DOCX · 只读");
    assert!(open_mixed["right_doc_info"].is_null());

    let mixed_sid = open_mixed["session_id"].as_str().unwrap();
    // `save_two_way_side` rejects saving the readonly left side
    let save_ro = backend.dispatch_rpc(
        "save_two_way_side",
        &json!({ "session_id": mixed_sid, "is_left": true }),
    );
    assert!(save_ro.is_err());

    // 3. Hard write-protection gate in `write_text_file_with_options` (extension + magic bytes)
    for target in [&docx_left, &doc_legacy, &disguised_zip, &disguised_ole] {
        let err = backend
            .write_text_file_with_options(target.to_str().unwrap(), "corrupted", None, None)
            .unwrap_err();
        assert!(
            err.contains("禁止"),
            "expected write protection error for {}, got: {err}",
            target.display()
        );
    }
    // Verify original bytes on disk were NOT overwritten
    assert_eq!(
        fs::read(&disguised_zip).unwrap(),
        freecompare_core::office::ZIP_MAGIC
    );

    // 4. `open_three_way_files` explicitly rejects Office files
    let err_3w = backend.open_three_way_files(
        docx_left.to_str().unwrap(),
        docx_right.to_str().unwrap(),
        txt_right.to_str().unwrap(),
        None,
        50,
    );
    assert!(err_3w.is_err());
    assert!(err_3w.unwrap_err().contains("三向合并"));

    // 5. `-qc` quick compare works on .docx files
    let inv_same = freecompare_core::CliInvocation::parse([
        "-qc",
        docx_left.to_str().unwrap(),
        docx_left.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        backend.execute_quick_compare(&inv_same),
        freecompare_core::exit_codes::BINARY_SAME
    );

    let inv_diff = freecompare_core::CliInvocation::parse([
        "-qc",
        docx_left.to_str().unwrap(),
        docx_right.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        backend.execute_quick_compare(&inv_diff),
        freecompare_core::exit_codes::IMPORTANT_DIFF
    );
}

#[test]
fn test_folder_scan_progress_and_cancel_rpc() {
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    fs::create_dir_all(left.path().join("sub")).unwrap();
    fs::create_dir_all(right.path().join("sub")).unwrap();
    fs::write(left.path().join("sub/a.txt"), "alpha").unwrap();
    fs::write(right.path().join("sub/a.txt"), "alpha").unwrap();

    let backend = AppBackend::new();
    let rx = backend.subscribe_scan_progress();

    let res = backend
        .dispatch_rpc(
            "scan_folder_diff",
            &json!({
                "left_dir": left.path().to_string_lossy(),
                "right_dir": right.path().to_string_lossy(),
                "scan_id": "scan-test-1",
                "options": {
                    "mode": "fast_metadata",
                    "ignore_case_names": false,
                    "exclude_globs": [],
                    "recursive": true
                }
            }),
        )
        .unwrap();
    assert_eq!(res["truncated"], false);

    let ev = rx.try_recv().expect("expected folder_scan_progress event");
    assert_eq!(ev.scan_id, "scan-test-1");
    assert!(ev.dirs_scanned >= 1);

    let cancel_idle = backend
        .dispatch_rpc("cancel_folder_scan", &json!({ "scan_id": "scan-test-1" }))
        .unwrap();
    assert_eq!(cancel_idle["cancelled"], false);
}

#[test]
fn test_compare_subfolder_progress_and_cancel_rpc() {
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    fs::create_dir_all(left.path().join("parent/sub")).unwrap();
    fs::create_dir_all(right.path().join("parent/sub")).unwrap();
    fs::write(left.path().join("parent/sub/a.txt"), "alpha").unwrap();
    fs::write(right.path().join("parent/sub/a.txt"), "alpha").unwrap();

    let backend = std::sync::Arc::new(AppBackend::new());
    let rx = backend.subscribe_scan_progress();

    let res = backend
        .dispatch_rpc(
            "compare_subfolder",
            &json!({
                "left_dir": left.path().to_string_lossy(),
                "right_dir": right.path().to_string_lossy(),
                "sub_rel": "parent",
                "scan_id": "sub-scan-test-1",
                "options": {
                    "mode": "fast_metadata",
                    "ignore_case_names": false,
                    "exclude_globs": [],
                    "recursive": true
                }
            }),
        )
        .unwrap();
    assert_eq!(res["relative_path"], "parent");

    let ev = rx.try_recv().expect("expected folder_scan_progress event");
    assert_eq!(ev.scan_id, "sub-scan-test-1");
    assert!(ev.dirs_scanned >= 1);

    let cancel_idle = backend
        .dispatch_rpc("cancel_folder_scan", &json!({ "scan_id": "sub-scan-test-1" }))
        .unwrap();
    assert_eq!(cancel_idle["cancelled"], false);

    // Test active cancellation via cancel_folder_scan while compare_subfolder is running
    for i in 0..400 {
        let dir_name = format!("parent/d_{i:03}");
        fs::create_dir_all(left.path().join(&dir_name)).unwrap();
        fs::create_dir_all(right.path().join(&dir_name)).unwrap();
        fs::write(left.path().join(&dir_name).join("f.txt"), "payload").unwrap();
        fs::write(right.path().join(&dir_name).join("f.txt"), "payload").unwrap();
    }

    let backend_bg = std::sync::Arc::clone(&backend);
    let left_str = left.path().to_string_lossy().to_string();
    let right_str = right.path().to_string_lossy().to_string();
    let handle = std::thread::spawn(move || {
        backend_bg.dispatch_rpc(
            "compare_subfolder",
            &json!({
                "left_dir": left_str,
                "right_dir": right_str,
                "sub_rel": "parent",
                "scan_id": "sub-scan-cancel-1",
                "options": {
                    "mode": "content_hash",
                    "ignore_case_names": false,
                    "exclude_globs": [],
                    "recursive": true
                }
            }),
        )
    });

    let ev_cancel = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("expected initial progress event before cancel");
    assert_eq!(ev_cancel.scan_id, "sub-scan-cancel-1");

    let cancel_active = backend
        .dispatch_rpc(
            "cancel_folder_scan",
            &json!({ "scan_id": "sub-scan-cancel-1" }),
        )
        .unwrap();
    assert_eq!(cancel_active["cancelled"], true);

    let err = handle.join().unwrap().unwrap_err();
    assert_eq!(err, "SCAN_CANCELLED");

    let cancel_after = backend
        .dispatch_rpc(
            "cancel_folder_scan",
            &json!({ "scan_id": "sub-scan-cancel-1" }),
        )
        .unwrap();
    assert_eq!(cancel_after["cancelled"], false);
}

#[test]
fn test_open_two_way_files_and_git_difftool_dir_with_empty_side_first_file() {
    let dir = tempdir().unwrap();
    let sample = dir.path().join("Sample.java");
    fs::write(&sample, "class Sample {}\n").unwrap();

    let backend = AppBackend::new();

    // 1. open_two_way_files allows one empty side (left_only or right_only)
    let left_only = backend
        .open_two_way_files(
            sample.to_str().unwrap(),
            "",
            freecompare_core::DiffOptions::default(),
            50,
        )
        .expect("left_only open_two_way_files should succeed");
    assert_eq!(left_only.right_path, "");
    assert_eq!(left_only.summary.stats.deleted_hunks, 1);

    let right_only = backend
        .open_two_way_files(
            "",
            sample.to_str().unwrap(),
            freecompare_core::DiffOptions::default(),
            50,
        )
        .expect("right_only open_two_way_files should succeed");
    assert_eq!(right_only.left_path, "");
    assert_eq!(right_only.summary.stats.inserted_hunks, 1);

    // Both empty must still error
    assert!(backend
        .open_two_way_files("", "", freecompare_core::DiffOptions::default(), 50)
        .is_err());

    // 2. configure_from_cli on a git-difftool dir pair where alphabetically first file is left_only
    let difftool_root = dir.path().join("git-difftool.test123");
    let left_dir = difftool_root.join("left");
    let right_dir = difftool_root.join("right");
    fs::create_dir_all(left_dir.join("a_pkg")).unwrap();
    fs::create_dir_all(left_dir.join("z_pkg")).unwrap();
    fs::create_dir_all(right_dir.join("z_pkg")).unwrap();

    fs::write(left_dir.join("a_pkg/DeletedFirst.java"), "class DeletedFirst {}\n").unwrap();
    fs::write(left_dir.join("z_pkg/Modified.java"), "class Modified { int v = 1; }\n").unwrap();
    fs::write(right_dir.join("z_pkg/Modified.java"), "class Modified { int v = 2; }\n").unwrap();
    fs::write(right_dir.join("z_pkg/Added.java"), "class Added {}\n").unwrap();

    let inv = freecompare_core::CliInvocation::parse([
        left_dir.to_string_lossy().as_ref(),
        right_dir.to_string_lossy().as_ref(),
    ])
    .unwrap();
    let launch = backend
        .configure_from_cli(&inv)
        .expect("configure_from_cli should succeed when first difftool file is left_only");
    assert_eq!(
        launch.kind,
        Some(freecompare_core::session::SessionKind::TwoWayText)
    );
    assert!(launch.session_id.is_some());
    assert_eq!(launch.right_path, "");
    assert_eq!(launch.sibling_files.len(), 3);
    assert_eq!(
        launch.sibling_files[0].relative_path,
        "a_pkg/DeletedFirst.java"
    );
    assert_eq!(launch.sibling_files[0].status, "left_only");
}
