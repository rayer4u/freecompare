//! FreeCompare Backend Commands & Session Dispatcher.
//!
//! Exposes high-speed viewport-sliced commands for 2-Way Text Diff, 3-Way Merge, and Folder Compare.
//! Supports both Tauri v2 Desktop IPC and local RPC HTTP bridge (used by `fc` / `bcompare` CLI launcher).

use freecompare_core::{
    cli_args::{exit_codes, CliInvocation, FavorSide, ForcedViewerKind, QuickCompareMode},
    detect_file_format, detect_line_ending_opt,
    diff::{
        three_way::{ConflictResolution, ThreeWayDiffResult, ThreeWayRow, ThreeWaySession},
        two_way::{DiffOptions, MergeDirection, TwoWayDiffResult, TwoWaySession, ViewportSliceDto},
    },
    encode_string, expand_path,
    folder::{
        apply_folder_item_operation, compare_folders, compare_folders_with_control,
        FolderCompareOptions, FolderDiffResult, FolderSyncActionKind,
    },
    is_sftp_uri, list_ssh_config_hosts, office,
    sftp::{prime_location_credentials, prime_location_credentials_with_opts, sftp_list_dir, SftpLocation},
    test_sftp_connection, vfs, EncodingKind, LineEnding, SaveSftpSiteInput, SessionKind,
    SessionManager, SessionRecord, SftpConnectOptions, SftpConnectionTestResult, SftpSitePublic,
    SftpSiteStore, SshHostEntry, StartupLaunchSession, TextBuffer, UserPreferences,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadTextFileResponse {
    pub content: String,
    pub path: String,
    pub line_count: usize,
    pub encoding: String,
    pub line_ending: String,
    pub readonly: bool,
    pub doc_info: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenTwoWayResponse {
    pub session_id: String,
    pub left_path: String,
    pub right_path: String,
    pub summary: TwoWayDiffResult,
    pub initial_slice: ViewportSliceDto,
    pub left_readonly: bool,
    pub right_readonly: bool,
    pub left_doc_info: Option<String>,
    pub right_doc_info: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenThreeWayResponse {
    pub session_id: String,
    pub left_path: String,
    pub base_path: String,
    pub right_path: String,
    pub output_path: Option<String>,
    pub summary: ThreeWayDiffResult,
    pub initial_rows: Vec<ThreeWayRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsEntryDto {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsListResponse {
    pub current_dir: String,
    pub parent_dir: Option<String>,
    pub entries: Vec<FsEntryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppInfoDto {
    pub name: String,
    pub version: String,
    pub git_hash: String,
    pub git_hash_short: String,
    pub git_dirty: bool,
    pub binary_path: String,
    pub target_triple: String,
    pub build_profile: String,
}

pub fn get_app_info() -> AppInfoDto {
    let binary_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    AppInfoDto {
        name: "FreeCompare".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        git_hash: env!("FC_GIT_HASH").to_string(),
        git_hash_short: env!("FC_GIT_HASH_SHORT").to_string(),
        git_dirty: env!("FC_GIT_DIRTY") == "true",
        binary_path,
        target_triple: env!("FC_TARGET_TRIPLE").to_string(),
        build_profile: if cfg!(debug_assertions) { "debug" } else { "release" }.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderScanProgressEvent {
    pub scan_id: String,
    pub dirs_scanned: usize,
    pub items_found: usize,
}

pub struct AppBackend {
    pub manager: SessionManager,
    pub sftp_sites: SftpSiteStore,
    pub exit_code: AtomicI32,
    active_scans: Mutex<HashMap<String, Arc<AtomicBool>>>,
    progress_subscribers: Mutex<Vec<mpsc::Sender<FolderScanProgressEvent>>>,
    scan_seq: AtomicU64,
}

impl Default for AppBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AppBackend {
    pub fn new() -> Self {
        Self {
            manager: SessionManager::new(),
            sftp_sites: SftpSiteStore::new_default(),
            exit_code: AtomicI32::new(0),
            active_scans: Mutex::new(HashMap::new()),
            progress_subscribers: Mutex::new(Vec::new()),
            scan_seq: AtomicU64::new(1),
        }
    }

    pub fn subscribe_scan_progress(&self) -> mpsc::Receiver<FolderScanProgressEvent> {
        let (tx, rx) = mpsc::channel();
        self.progress_subscribers.lock().push(tx);
        rx
    }

    fn emit_scan_progress(&self, ev: FolderScanProgressEvent) {
        let mut subs = self.progress_subscribers.lock();
        subs.retain(|tx| tx.send(ev.clone()).is_ok());
    }

    pub fn cancel_folder_scan(&self, scan_id: Option<&str>) -> bool {
        let guard = self.active_scans.lock();
        if let Some(id) = scan_id {
            if let Some(flag) = guard.get(id) {
                flag.store(true, Ordering::SeqCst);
                return true;
            }
            return false;
        }
        if guard.is_empty() {
            return false;
        }
        for flag in guard.values() {
            flag.store(true, Ordering::SeqCst);
        }
        true
    }

    pub fn prime_saved_sftp_credentials(&self, raw: &str) {
        let trimmed = raw.trim();
        if !is_sftp_uri(trimmed) {
            return;
        }
        let Ok(loc) = SftpLocation::parse(trimmed) else {
            return;
        };
        if loc.password.is_some() {
            prime_location_credentials(&loc);
            return;
        }
        if let Some(site) =
            self.sftp_sites
                .find_matching_site(&loc.host, loc.port, loc.user.as_deref())
        {
            if let Ok(opts) = self.sftp_sites.build_connect_options(&site.id, None) {
                prime_location_credentials_with_opts(&loc, &opts);
            }
        }
    }

    /// Configures startup session from a parsed `CliInvocation` (supports 0..4 paths + BC flags).
    pub fn configure_from_cli(&self, inv: &CliInvocation) -> Result<StartupLaunchSession, String> {
        let paths = &inv.paths;
        let seq_index = std::env::var("GIT_DIFF_PATH_COUNTER")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let seq_total = std::env::var("GIT_DIFF_PATH_TOTAL")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        match paths.len() {
            0 => {
                let kind = match inv.forced_viewer {
                    Some(ForcedViewerKind::TextCompare) => Some(SessionKind::TwoWayText),
                    Some(ForcedViewerKind::FolderCompare) => Some(SessionKind::FolderCompare),
                    Some(ForcedViewerKind::TextMerge) => Some(SessionKind::ThreeWayMerge),
                    None => None,
                };
                let launch = StartupLaunchSession {
                    kind,
                    session_id: None,
                    title: "新建比较".to_string(),
                    left_path: String::new(),
                    right_path: String::new(),
                    base_path: None,
                    output_path: inv
                        .merge_output
                        .as_ref()
                        .map(|p| expand_path(p).to_string_lossy().to_string()),
                    titles: inv.titles.clone(),
                    readonly: inv.readonly,
                    expand_all: inv.expand_all,
                    filters: inv.filters.clone(),
                    review_mode: inv.review_mode,
                    seq_index,
                    seq_total,
                    sibling_files: Vec::new(),
                };
                *self.manager.startup_session.write() = Some(launch.clone());
                Ok(launch)
            }
            1 => {
                // Single path provided (right side optional!)
                let p0 = expand_path(&paths[0]);
                let left = canonical_or_display(&p0);
                let title = inv.titles[0]
                    .clone()
                    .unwrap_or_else(|| file_name_label(&p0));
                let is_dir = inv.forced_viewer == Some(ForcedViewerKind::FolderCompare)
                    || vfs::is_dir(&left);
                let kind = if is_dir {
                    SessionKind::FolderCompare
                } else {
                    SessionKind::TwoWayText
                };
                let launch = StartupLaunchSession {
                    kind: Some(kind),
                    session_id: None,
                    title,
                    left_path: left,
                    right_path: String::new(),
                    base_path: None,
                    output_path: None,
                    titles: inv.titles.clone(),
                    readonly: inv.readonly,
                    expand_all: inv.expand_all,
                    filters: inv.filters.clone(),
                    review_mode: inv.review_mode,
                    seq_index,
                    seq_total,
                    sibling_files: Vec::new(),
                };
                *self.manager.startup_session.write() = Some(launch.clone());
                Ok(launch)
            }
            2 => {
                let p0 = expand_path(&paths[0]);
                let p1 = expand_path(&paths[1]);
                let left = canonical_or_display(&p0);
                let right = canonical_or_display(&p1);
                let left_name = inv.titles[0]
                    .clone()
                    .unwrap_or_else(|| file_name_label(&p0));
                let right_name = inv.titles[1]
                    .clone()
                    .unwrap_or_else(|| file_name_label(&p1));
                let title = format!("{left_name} ↔ {right_name}");

                let is_dir = inv.forced_viewer == Some(ForcedViewerKind::FolderCompare)
                    || (vfs::is_dir(&left) && vfs::is_dir(&right));

                if is_dir {
                    if inv.forced_viewer != Some(ForcedViewerKind::FolderCompare)
                        && freecompare_core::is_git_difftool_dir_pair(&left, &right)
                    {
                        let flattened =
                            freecompare_core::collect_git_difftool_flattened_files(&left, &right);
                        if let Some(first) = flattened.first() {
                            let session_id = self
                                .open_two_way_files(
                                    &first.left_full_path,
                                    &first.right_full_path,
                                    DiffOptions::default(),
                                    200,
                                )
                                .ok()
                                .map(|r| r.session_id);
                            let first_title = Path::new(&first.relative_path)
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| first.relative_path.clone());
                            let launch = StartupLaunchSession {
                                kind: Some(SessionKind::TwoWayText),
                                session_id,
                                title: first_title,
                                left_path: first.left_full_path.clone(),
                                right_path: first.right_full_path.clone(),
                                base_path: None,
                                output_path: None,
                                titles: inv.titles.clone(),
                                readonly: inv.readonly,
                                expand_all: inv.expand_all,
                                filters: inv.filters.clone(),
                                review_mode: inv.review_mode,
                                seq_index,
                                seq_total,
                                sibling_files: flattened,
                            };
                            *self.manager.startup_session.write() = Some(launch.clone());
                            return Ok(launch);
                        }
                    }

                    self.manager.record_recent(
                        title.clone(),
                        SessionKind::FolderCompare,
                        left.clone(),
                        right.clone(),
                        None,
                        None,
                    );
                    let launch = StartupLaunchSession {
                        kind: Some(SessionKind::FolderCompare),
                        session_id: None,
                        title,
                        left_path: left,
                        right_path: right,
                        base_path: None,
                        output_path: None,
                        titles: inv.titles.clone(),
                        readonly: inv.readonly,
                        expand_all: inv.expand_all,
                        filters: inv.filters.clone(),
                        review_mode: inv.review_mode,
                        seq_index,
                        seq_total,
                        sibling_files: Vec::new(),
                    };
                    *self.manager.startup_session.write() = Some(launch.clone());
                    Ok(launch)
                } else {
                    let resp =
                        self.open_two_way_files(&left, &right, DiffOptions::default(), 200)?;
                    let launch = StartupLaunchSession {
                        kind: Some(SessionKind::TwoWayText),
                        session_id: Some(resp.session_id),
                        title,
                        left_path: left,
                        right_path: right,
                        base_path: None,
                        output_path: inv
                            .merge_output
                            .as_ref()
                            .map(|p| expand_path(p).to_string_lossy().to_string()),
                        titles: inv.titles.clone(),
                        readonly: inv.readonly,
                        expand_all: inv.expand_all,
                        filters: inv.filters.clone(),
                        review_mode: inv.review_mode,
                        seq_index,
                        seq_total,
                        sibling_files: Vec::new(),
                    };
                    *self.manager.startup_session.write() = Some(launch.clone());
                    Ok(launch)
                }
            }
            _ => {
                // 3 or 4 paths: Beyond Compare & Git mergetool standard ordering:
                // path[0] = Left (LOCAL), path[1] = Right (REMOTE), path[2] = Center (BASE), path[3] = Output (MERGED)
                let p0 = expand_path(&paths[0]);
                let p1 = expand_path(&paths[1]);
                let p2 = expand_path(&paths[2]);
                let left = canonical_or_display(&p0);
                let right = canonical_or_display(&p1);
                let base = canonical_or_display(&p2);
                let out = inv
                    .resolved_merge_output_path()
                    .map(|p| canonical_or_display(&expand_path(p)));

                let title = inv.titles[3]
                    .clone()
                    .or_else(|| inv.titles[0].clone())
                    .unwrap_or_else(|| format!("3-Way: {}", file_name_label(&p0)));

                let resp =
                    self.open_three_way_files(&left, &base, &right, out.clone(), 400)?;

                // Apply `-favorleft` / `-favorright` if requested
                if let Some(favor) = inv.favor {
                    let resolution = match favor {
                        FavorSide::Left => ConflictResolution::UseLeft,
                        FavorSide::Right => ConflictResolution::UseRight,
                    };
                    if let Some(session) = self
                        .manager
                        .three_way_sessions
                        .write()
                        .get_mut(&resp.session_id)
                    {
                        for hunk in &mut session.hunks {
                            if hunk.resolution == ConflictResolution::Unresolved {
                                hunk.resolution = resolution;
                            }
                        }
                        session.recompute();
                    }
                }

                // In 3-way merge (`git mergetool`), default exit code is 1 (unresolved/aborted)
                // until the user explicitly saves the merged result (which flips it to 0)!
                self.exit_code
                    .store(exit_codes::MERGE_CONFLICT_OR_ABORTED, Ordering::SeqCst);

                let launch = StartupLaunchSession {
                    kind: Some(SessionKind::ThreeWayMerge),
                    session_id: Some(resp.session_id),
                    title,
                    left_path: left,
                    right_path: right,
                    base_path: Some(base),
                    output_path: out,
                    titles: inv.titles.clone(),
                    readonly: inv.readonly,
                    expand_all: inv.expand_all,
                    filters: inv.filters.clone(),
                    review_mode: inv.review_mode,
                    seq_index,
                    seq_total,
                    sibling_files: Vec::new(),
                };
                *self.manager.startup_session.write() = Some(launch.clone());
                Ok(launch)
            }
        }
    }

    /// Legacy helper wrapping `configure_from_cli` for simple path slices.
    pub fn configure_startup_paths(&self, paths: &[PathBuf]) -> Result<StartupLaunchSession, String> {
        let inv = CliInvocation {
            paths: paths.to_vec(),
            wait_for_ui: true,
            ..Default::default()
        };
        self.configure_from_cli(&inv)
    }

    /// Executes `-qc` / `-quickcompare` headlessly and returns standard Beyond Compare exit code.
    pub fn execute_quick_compare(&self, inv: &CliInvocation) -> i32 {
        if inv.paths.len() < 2 {
            return exit_codes::ERROR_OR_MISSING_ARGS;
        }
        let left = expand_path(&inv.paths[0]);
        let right = expand_path(&inv.paths[1]);
        let left_str = canonical_or_display(&left);
        let right_str = canonical_or_display(&right);
        if !vfs::exists(&left_str) || !vfs::exists(&right_str) {
            return exit_codes::ERROR_OR_MISSING_ARGS;
        }

        if vfs::is_dir(&left_str) && vfs::is_dir(&right_str) {
            let Ok(res) = compare_folders(&left_str, &right_str, &FolderCompareOptions::default())
            else {
                return exit_codes::ERROR_OR_MISSING_ARGS;
            };
            if res.stats.modified_items == 0
                && res.stats.left_only_items == 0
                && res.stats.right_only_items == 0
            {
                return exit_codes::SAME;
            }
            return exit_codes::FOLDER_MIXED_OR_DIFF;
        }

        let mode = inv.quick_compare.unwrap_or(QuickCompareMode::RulesBased);
        let Ok(b1) = vfs::read_bytes(&left_str) else {
            return exit_codes::ERROR_OR_MISSING_ARGS;
        };
        let Ok(b2) = vfs::read_bytes(&right_str) else {
            return exit_codes::ERROR_OR_MISSING_ARGS;
        };

        match mode {
            QuickCompareMode::Size => {
                if b1.len() == b2.len() {
                    exit_codes::BINARY_SAME
                } else {
                    exit_codes::BINARY_DIFF
                }
            }
            QuickCompareMode::Binary | QuickCompareMode::Crc => {
                if b1 == b2 {
                    exit_codes::BINARY_SAME
                } else {
                    exit_codes::BINARY_DIFF
                }
            }
            QuickCompareMode::RulesBased => {
                if b1 == b2 {
                    return exit_codes::BINARY_SAME;
                }
                let Ok(s_exact) =
                    TwoWaySession::from_files(&left_str, &right_str, DiffOptions::default())
                else {
                    return exit_codes::ERROR_OR_MISSING_ARGS;
                };
                if s_exact.summary().hunks.is_empty() {
                    return exit_codes::RULES_SAME;
                }
                // Check if differences are only whitespace/case (unimportant diff = 13)
                let relaxed_opts = DiffOptions {
                    ignore_whitespace: true,
                    ignore_case: true,
                    show_only_diffs: false,
                    context_lines: 3,
                };
                if let Ok(s_relaxed) =
                    TwoWaySession::from_files(&left_str, &right_str, relaxed_opts)
                {
                    if s_relaxed.summary().hunks.is_empty() {
                        return exit_codes::UNIMPORTANT_DIFF;
                    }
                }
                exit_codes::IMPORTANT_DIFF
            }
        }
    }

    pub fn get_startup_session(&self) -> Option<StartupLaunchSession> {
        self.manager.startup_session.read().clone()
    }

    pub fn get_recent_sessions(&self) -> Vec<SessionRecord> {
        self.manager.recent_records.read().clone()
    }

    pub fn clear_recent_sessions(&self) {
        self.manager.clear_recent();
    }

    pub fn get_user_preferences(&self) -> UserPreferences {
        self.manager.get_preferences()
    }

    pub fn update_user_preferences(&self, prefs: UserPreferences) -> UserPreferences {
        self.manager.update_preferences(prefs)
    }

    /// Lists local directory contents or remote `sftp://` directory contents for File/Folder Browser Modal.
    pub fn list_local_dir(&self, dir_path: Option<&str>) -> Result<FsListResponse, String> {
        self.list_dir_with_options(dir_path, None)
    }

    pub fn list_dir_with_options(
        &self,
        dir_path: Option<&str>,
        sftp_opts: Option<&SftpConnectOptions>,
    ) -> Result<FsListResponse, String> {
        if let Some(raw) = dir_path.map(str::trim).filter(|s| !s.is_empty()) {
            if is_sftp_uri(raw) {
                if sftp_opts.is_none() {
                    self.prime_saved_sftp_credentials(raw);
                }
                let listing =
                    sftp_list_dir(raw, sftp_opts).map_err(|e| format!("无法读取 SFTP 目录 {raw}: {e}"))?;
                return Ok(FsListResponse {
                    current_dir: listing.current_uri,
                    parent_dir: listing.parent_uri,
                    entries: listing
                        .entries
                        .into_iter()
                        .map(|e| FsEntryDto {
                            name: e.name,
                            path: e.uri,
                            is_dir: e.is_dir,
                            size: e.size,
                        })
                        .collect(),
                });
            }
        }

        let target = match dir_path.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(p) => expand_path(p),
            None => self
                .manager
                .get_preferences()
                .last_browsed_dir
                .filter(|s| !s.is_empty())
                .map(expand_path)
                .filter(|p| p.exists())
                .or_else(|| std::env::current_dir().ok())
                .or_else(|| {
                    std::env::var("HOME")
                        .or_else(|_| std::env::var("USERPROFILE"))
                        .ok()
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| PathBuf::from("/")),
        };

        let resolved = if target.is_file() {
            target
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or(target)
        } else {
            target
        };

        let canonical = resolved
            .canonicalize()
            .unwrap_or_else(|_| resolved.clone());

        let rd = std::fs::read_dir(&canonical)
            .map_err(|e| format!("无法读取目录 {}: {e}", canonical.display()))?;

        let mut entries = Vec::new();
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            let path = item.path().to_string_lossy().to_string();
            let meta = item.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = meta
                .as_ref()
                .map(|m| if m.is_file() { m.len() } else { 0 })
                .unwrap_or(0);
            entries.push(FsEntryDto {
                name,
                path,
                is_dir,
                size,
            });
        }

        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        let parent_dir = canonical
            .parent()
            .map(|p| p.to_string_lossy().to_string());

        let current_dir_str = canonical.to_string_lossy().to_string();
        let mut prefs = self.manager.get_preferences();
        if prefs.last_browsed_dir.as_deref() != Some(&current_dir_str) {
            prefs.last_browsed_dir = Some(current_dir_str.clone());
            self.manager.update_preferences(prefs);
        }

        Ok(FsListResponse {
            current_dir: current_dir_str,
            parent_dir,
            entries,
        })
    }

    pub fn read_text_file(&self, path: &str) -> Result<ReadTextFileResponse, String> {
        self.prime_saved_sftp_credentials(path);
        let expanded = expand_path(path);
        let raw_str = expanded.to_string_lossy().to_string();
        let display_path = canonical_or_display(&expanded);
        if office::is_office_path(&raw_str) {
            let doc = office::load_office_document(&raw_str)
                .map_err(|e| format!("无法读取 Office 文件 ({raw_str}): {e}"))?;
            let buffer = TextBuffer::from_str_content(&doc.text);
            return Ok(ReadTextFileResponse {
                content: buffer.full_text(),
                path: display_path,
                line_count: buffer.line_count(),
                encoding: "UTF-8".to_string(),
                line_ending: "LF (Unix/macOS)".to_string(),
                readonly: true,
                doc_info: Some(doc.doc_info),
            });
        }
        let buffer = TextBuffer::from_file(&expanded)
            .map_err(|e| format!("无法读取文件 ({raw_str}): {e}"))?;
        Ok(ReadTextFileResponse {
            content: buffer.full_text(),
            path: display_path,
            line_count: buffer.line_count(),
            encoding: buffer.encoding().label().to_string(),
            line_ending: buffer.line_ending().label().to_string(),
            readonly: false,
            doc_info: None,
        })
    }

    pub fn write_text_file(&self, path: &str, content: &str) -> Result<(), String> {
        self.write_text_file_with_options(path, content, None, None)
    }

    pub fn write_text_file_with_options(
        &self,
        path: &str,
        content: &str,
        encoding: Option<&str>,
        line_ending: Option<&str>,
    ) -> Result<(), String> {
        self.prime_saved_sftp_credentials(path);
        let expanded = expand_path(path);
        let path_str = expanded.to_string_lossy().to_string();
        if let Ok(loc) = SftpLocation::parse(&path_str) {
            prime_location_credentials(&loc);
        }
        office::ensure_writable_text_target(&path_str)?;

        let explicit_encoding = encoding.and_then(EncodingKind::from_label_or_name);
        let explicit_line_ending = line_ending.and_then(LineEnding::from_label_or_name);

        let existing_format = if (explicit_encoding.is_none() || explicit_line_ending.is_none())
            && vfs::is_file(&path_str)
        {
            detect_file_format(&expanded).ok()
        } else {
            None
        };

        let target_encoding = explicit_encoding
            .or_else(|| existing_format.map(|(enc, _)| enc))
            .unwrap_or(EncodingKind::Utf8);

        let target_line_ending = explicit_line_ending
            .or_else(|| existing_format.and_then(|(_, le)| le))
            .or_else(|| detect_line_ending_opt(content))
            .unwrap_or(if cfg!(windows) {
                LineEnding::CrLf
            } else {
                LineEnding::Lf
            });

        let formatted = target_line_ending.apply_to(content);
        let bytes = encode_string(&formatted, target_encoding);
        vfs::write_bytes(&path_str, &bytes)
            .map_err(|e| format!("无法保存文件 ({path_str}): {e}"))
    }

    pub fn list_ssh_config_hosts(&self) -> Vec<SshHostEntry> {
        list_ssh_config_hosts()
    }

    pub fn list_sftp_sites(&self) -> Vec<SftpSitePublic> {
        self.sftp_sites.list_sites()
    }

    pub fn save_sftp_site(&self, input: SaveSftpSiteInput) -> Result<SftpSitePublic, String> {
        self.sftp_sites.save_site(input)
    }

    pub fn delete_sftp_site(&self, id: &str) -> Result<bool, String> {
        self.sftp_sites.delete_site(id)
    }

    pub fn test_sftp_connection(
        &self,
        opts: &SftpConnectOptions,
    ) -> Result<SftpConnectionTestResult, String> {
        test_sftp_connection(opts)
    }

    pub fn open_two_way_files(
        &self,
        left_path: &str,
        right_path: &str,
        options: DiffOptions,
        initial_row_count: usize,
    ) -> Result<OpenTwoWayResponse, String> {
        let left_trimmed = left_path.trim();
        let right_trimmed = right_path.trim();
        if left_trimmed.is_empty() && right_trimmed.is_empty() {
            return Err("无法读取文件: 左右路径均为空".to_string());
        }
        if !left_trimmed.is_empty() {
            self.prime_saved_sftp_credentials(left_trimmed);
        }
        if !right_trimmed.is_empty() {
            self.prime_saved_sftp_credentials(right_trimmed);
        }
        let left_expanded = if left_trimmed.is_empty() {
            PathBuf::new()
        } else {
            expand_path(left_trimmed)
        };
        let right_expanded = if right_trimmed.is_empty() {
            PathBuf::new()
        } else {
            expand_path(right_trimmed)
        };
        let left_str = if left_trimmed.is_empty() {
            String::new()
        } else {
            canonical_or_display(&left_expanded)
        };
        let right_str = if right_trimmed.is_empty() {
            String::new()
        } else {
            canonical_or_display(&right_expanded)
        };
        let session = TwoWaySession::from_files(&left_expanded, &right_expanded, options)
            .map_err(|e| format!("无法读取文件 ({left_str} vs {right_str}): {e}"))?;
        let summary = session.summary();
        let initial_slice = session.get_viewport_slice(0, initial_row_count);
        let left_readonly = session.left_readonly;
        let right_readonly = session.right_readonly;
        let left_doc_info = session.left_doc_info.clone();
        let right_doc_info = session.right_doc_info.clone();
        let session_id = self.manager.allocate_id("text");
        self.manager
            .two_way_sessions
            .write()
            .insert(session_id.clone(), session);

        let title = match (left_trimmed.is_empty(), right_trimmed.is_empty()) {
            (false, false) => format!(
                "{} ↔ {}",
                file_name_label(&left_expanded),
                file_name_label(&right_expanded)
            ),
            (false, true) => file_name_label(&left_expanded),
            (true, false) => file_name_label(&right_expanded),
            (true, true) => "新建比较".to_string(),
        };
        self.manager.record_recent(
            title,
            SessionKind::TwoWayText,
            left_str.clone(),
            right_str.clone(),
            None,
            None,
        );

        Ok(OpenTwoWayResponse {
            session_id,
            left_path: left_str,
            right_path: right_str,
            summary,
            initial_slice,
            left_readonly,
            right_readonly,
            left_doc_info,
            right_doc_info,
        })
    }

    pub fn open_two_way_strings(
        &self,
        left_content: &str,
        right_content: &str,
        options: DiffOptions,
        initial_row_count: usize,
    ) -> OpenTwoWayResponse {
        let mut session = TwoWaySession::from_strings(left_content, right_content, options);
        session.syntax_ext = Some("rs".to_string());
        let summary = session.summary();
        let initial_slice = session.get_viewport_slice(0, initial_row_count);
        let session_id = self.manager.allocate_id("text");
        self.manager
            .two_way_sessions
            .write()
            .insert(session_id.clone(), session);
        OpenTwoWayResponse {
            session_id,
            left_path: "crates/core/src/diff/engine.rs (Left)".to_string(),
            right_path: "crates/core/src/diff/engine.rs (Right)".to_string(),
            summary,
            initial_slice,
            left_readonly: false,
            right_readonly: false,
            left_doc_info: None,
            right_doc_info: None,
        }
    }

    pub fn get_two_way_viewport(
        &self,
        session_id: &str,
        start_row: usize,
        count: usize,
    ) -> Result<ViewportSliceDto, String> {
        let guard = self.manager.two_way_sessions.read();
        let session = guard
            .get(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        Ok(session.get_viewport_slice(start_row, count))
    }

    pub fn merge_two_way_hunk(
        &self,
        session_id: &str,
        hunk_id: usize,
        direction: MergeDirection,
        viewport_start: usize,
        viewport_count: usize,
    ) -> Result<(TwoWayDiffResult, ViewportSliceDto), String> {
        let mut guard = self.manager.two_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        let summary = session
            .merge_hunk(hunk_id, direction)
            .map_err(|e| e.to_string())?;
        let slice = session.get_viewport_slice(viewport_start, viewport_count);
        Ok((summary, slice))
    }

    pub fn update_two_way_options(
        &self,
        session_id: &str,
        options: DiffOptions,
        viewport_start: usize,
        viewport_count: usize,
    ) -> Result<(TwoWayDiffResult, ViewportSliceDto), String> {
        let mut guard = self.manager.two_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        session.set_options(options);
        Ok((
            session.summary(),
            session.get_viewport_slice(viewport_start, viewport_count),
        ))
    }

    pub fn edit_two_way_line(
        &self,
        session_id: &str,
        is_left: bool,
        line_idx: usize,
        new_content: String,
        viewport_start: usize,
        viewport_count: usize,
    ) -> Result<(TwoWayDiffResult, ViewportSliceDto), String> {
        let mut guard = self.manager.two_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        let summary = session
            .edit_side_line(is_left, line_idx, new_content)
            .map_err(|e| e.to_string())?;
        let slice = session.get_viewport_slice(viewport_start, viewport_count);
        Ok((summary, slice))
    }

    pub fn undo_two_way_side(
        &self,
        session_id: &str,
        is_left: bool,
        viewport_start: usize,
        viewport_count: usize,
    ) -> Result<(TwoWayDiffResult, ViewportSliceDto), String> {
        let mut guard = self.manager.two_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        let summary = session.undo(is_left);
        let slice = session.get_viewport_slice(viewport_start, viewport_count);
        Ok((summary, slice))
    }

    pub fn save_two_way_side(
        &self,
        session_id: &str,
        is_left: bool,
        target_path: Option<&str>,
    ) -> Result<TwoWayDiffResult, String> {
        let mut guard = self.manager.two_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        if let Some(target) = target_path {
            office::ensure_writable_text_target(target)?;
        } else if (is_left && session.left_readonly) || (!is_left && session.right_readonly) {
            return Err("Office 文档处于只读比对模式，禁止保存".to_string());
        }
        let path_ref = target_path.map(Path::new);
        if is_left {
            session.left.save(path_ref).map_err(|e| e.to_string())?;
        } else {
            session.right.save(path_ref).map_err(|e| e.to_string())?;
        }
        Ok(session.summary())
    }

    pub fn open_three_way_files(
        &self,
        left_path: &str,
        base_path: &str,
        right_path: &str,
        output_path: Option<String>,
        initial_row_count: usize,
    ) -> Result<OpenThreeWayResponse, String> {
        self.prime_saved_sftp_credentials(left_path);
        self.prime_saved_sftp_credentials(base_path);
        self.prime_saved_sftp_credentials(right_path);
        if let Some(ref out) = output_path {
            self.prime_saved_sftp_credentials(out);
        }
        let left_expanded = expand_path(left_path);
        let base_expanded = expand_path(base_path);
        let right_expanded = expand_path(right_path);
        let out_buf = output_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_path);
        let out_str = out_buf.as_ref().map(|p| p.to_string_lossy().to_string());

        let session = ThreeWaySession::from_files(
            &left_expanded,
            &base_expanded,
            &right_expanded,
            out_buf,
        )
        .map_err(|e| e.to_string())?;
        let summary = session.summary();
        let initial_rows = session.get_viewport_rows(0, initial_row_count);
        let session_id = self.manager.allocate_id("merge");
        self.manager
            .three_way_sessions
            .write()
            .insert(session_id.clone(), session);

        let left_str = canonical_or_display(&left_expanded);
        let base_str = canonical_or_display(&base_expanded);
        let right_str = canonical_or_display(&right_expanded);

        self.manager.record_recent(
            format!("3-Way: {}", file_name_label(&left_expanded)),
            SessionKind::ThreeWayMerge,
            left_str.clone(),
            right_str.clone(),
            Some(base_str.clone()),
            out_str.clone(),
        );

        Ok(OpenThreeWayResponse {
            session_id,
            left_path: left_str,
            base_path: base_str,
            right_path: right_str,
            output_path: out_str,
            summary,
            initial_rows,
        })
    }

    pub fn resolve_three_way_conflict(
        &self,
        session_id: &str,
        hunk_id: usize,
        resolution: ConflictResolution,
    ) -> Result<ThreeWayDiffResult, String> {
        let mut guard = self.manager.three_way_sessions.write();
        let session = guard
            .get_mut(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        Ok(session.resolve_hunk(hunk_id, resolution))
    }

    pub fn save_three_way_merged(
        &self,
        session_id: &str,
        target_path: Option<&str>,
    ) -> Result<(), String> {
        let guard = self.manager.three_way_sessions.read();
        let session = guard
            .get(session_id)
            .ok_or_else(|| format!("Session not found: {session_id}"))?;
        session
            .save_merged(target_path.map(Path::new))
            .map_err(|e| e.to_string())
    }
}

struct ActiveScanGuard<'a> {
    backend: &'a AppBackend,
    scan_key: String,
    cancel_flag: Arc<AtomicBool>,
}

impl Drop for ActiveScanGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.backend.active_scans.lock();
        if guard
            .get(&self.scan_key)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.cancel_flag))
        {
            guard.remove(&self.scan_key);
        }
    }
}

impl AppBackend {
    fn register_active_scan(
        &self,
        scan_id: Option<&str>,
    ) -> (String, Arc<AtomicBool>, ActiveScanGuard<'_>) {
        let scan_key = scan_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("scan-{}", self.scan_seq.fetch_add(1, Ordering::Relaxed)));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.active_scans
            .lock()
            .insert(scan_key.clone(), Arc::clone(&cancel_flag));
        let guard = ActiveScanGuard {
            backend: self,
            scan_key: scan_key.clone(),
            cancel_flag: Arc::clone(&cancel_flag),
        };
        (scan_key, cancel_flag, guard)
    }

    pub fn scan_folder_diff(
        &self,
        left_dir: &str,
        right_dir: &str,
        options: FolderCompareOptions,
    ) -> Result<FolderDiffResult, String> {
        self.scan_folder_diff_with_id(left_dir, right_dir, options, None)
    }

    pub fn scan_folder_diff_with_id(
        &self,
        left_dir: &str,
        right_dir: &str,
        options: FolderCompareOptions,
        scan_id: Option<&str>,
    ) -> Result<FolderDiffResult, String> {
        self.prime_saved_sftp_credentials(left_dir);
        self.prime_saved_sftp_credentials(right_dir);
        let left_expanded = expand_path(left_dir);
        let right_expanded = expand_path(right_dir);
        let left_display = canonical_or_display(&left_expanded);
        let right_display = canonical_or_display(&right_expanded);

        let (scan_key, cancel_flag, _active_guard) = self.register_active_scan(scan_id);

        let progress_cb = |dirs_scanned: usize, items_found: usize| {
            self.emit_scan_progress(FolderScanProgressEvent {
                scan_id: scan_key.clone(),
                dirs_scanned,
                items_found,
            });
        };

        let res = compare_folders_with_control(
            &left_expanded,
            &right_expanded,
            &options,
            Some(&cancel_flag),
            Some(&progress_cb),
        )
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::Interrupted && e.to_string() == "SCAN_CANCELLED" {
                "SCAN_CANCELLED".to_string()
            } else {
                format!("无法扫描目录 ({left_display} vs {right_display}): {e}")
            }
        })?;
        self.manager.record_recent(
            format!(
                "{} ↔ {}",
                file_name_label(&left_expanded),
                file_name_label(&right_expanded)
            ),
            SessionKind::FolderCompare,
            left_display,
            right_display,
            None,
            None,
        );
        Ok(res)
    }

    pub fn compare_subfolder(
        &self,
        left_dir: &str,
        right_dir: &str,
        sub_rel: &str,
        options: FolderCompareOptions,
    ) -> Result<freecompare_core::folder::FolderSubtreeResult, String> {
        self.compare_subfolder_with_id(left_dir, right_dir, sub_rel, options, None)
    }

    pub fn compare_subfolder_with_id(
        &self,
        left_dir: &str,
        right_dir: &str,
        sub_rel: &str,
        options: FolderCompareOptions,
        scan_id: Option<&str>,
    ) -> Result<freecompare_core::folder::FolderSubtreeResult, String> {
        self.prime_saved_sftp_credentials(left_dir);
        self.prime_saved_sftp_credentials(right_dir);
        let left_expanded = expand_path(left_dir);
        let right_expanded = expand_path(right_dir);

        let (scan_key, cancel_flag, _active_guard) = self.register_active_scan(scan_id);

        let progress_cb = |dirs_scanned: usize, items_found: usize| {
            self.emit_scan_progress(FolderScanProgressEvent {
                scan_id: scan_key.clone(),
                dirs_scanned,
                items_found,
            });
        };

        freecompare_core::folder::compare_subfolder_with_control(
            &left_expanded,
            &right_expanded,
            sub_rel,
            &options,
            Some(&cancel_flag),
            Some(&progress_cb),
        )
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::Interrupted && e.to_string() == "SCAN_CANCELLED" {
                "SCAN_CANCELLED".to_string()
            } else {
                format!("无法嵌套比较子目录 ({sub_rel}): {e}")
            }
        })
    }

    pub fn sync_folder_item(
        &self,
        left_dir: &str,
        right_dir: &str,
        relative_path: &str,
        action: FolderSyncActionKind,
        options: FolderCompareOptions,
    ) -> Result<FolderDiffResult, String> {
        self.prime_saved_sftp_credentials(left_dir);
        self.prime_saved_sftp_credentials(right_dir);
        let left_expanded = expand_path(left_dir);
        let right_expanded = expand_path(right_dir);
        apply_folder_item_operation(
            &left_expanded,
            &right_expanded,
            relative_path,
            action,
        )
        .map_err(|e| e.to_string())?;
        compare_folders(&left_expanded, &right_expanded, &options).map_err(|e| e.to_string())
    }

    /// Unified JSON RPC dispatcher used by both Tauri IPC and the `fc` CLI UI Server.
    pub fn dispatch_rpc(&self, cmd: &str, args: &Value) -> Result<Value, String> {
        match cmd {
            "get_app_info" => Ok(json!(get_app_info())),
            "get_startup_session" => Ok(json!(self.get_startup_session())),
            "get_recent_sessions" => Ok(json!(self.get_recent_sessions())),
            "clear_recent_sessions" => {
                self.clear_recent_sessions();
                Ok(json!({ "cleared": true }))
            }
            "get_user_preferences" => Ok(json!(self.get_user_preferences())),
            "update_user_preferences" => {
                let mut current = self.get_user_preferences();
                if let Some(t) = args["theme"].as_str() {
                    current.theme = t.to_string();
                }
                if let Some(l) = args["language"].as_str() {
                    current.language = l.to_string();
                }
                if let Some(b) = args["ignore_whitespace"].as_bool() {
                    current.ignore_whitespace = b;
                }
                if let Some(b) = args["ignore_case"].as_bool() {
                    current.ignore_case = b;
                }
                if let Some(f) = args["text_row_filter"].as_str() {
                    current.text_row_filter = f.to_string();
                }
                if let Some(m) = args["folder_compare_mode"].as_str() {
                    current.folder_compare_mode = m.to_string();
                }
                if let Some(s) = args["folder_filter_status"].as_str() {
                    current.folder_filter_status = s.to_string();
                }
                if let Some(b) = args["show_files_sidebar"].as_bool() {
                    current.show_files_sidebar = b;
                }
                if let Some(d) = args["last_browsed_dir"].as_str() {
                    current.last_browsed_dir = Some(d.to_string());
                }
                if let Some(w) = args["window_width"].as_u64() {
                    current.window_width = (w as u32).max(640);
                }
                if let Some(h) = args["window_height"].as_u64() {
                    current.window_height = (h as u32).max(480);
                }
                if let Some(x) = args["window_x"].as_i64() {
                    current.window_x = Some(x as i32);
                }
                if let Some(y) = args["window_y"].as_i64() {
                    current.window_y = Some(y as i32);
                }
                if let Some(m) = args["window_maximized"].as_bool() {
                    current.window_maximized = m;
                }
                if let Some(b) = args["show_line_inspector"].as_bool() {
                    current.show_line_inspector = b;
                }
                if let Some(fs) = args["editor_font_size"].as_u64() {
                    current.editor_font_size = (fs as u32).clamp(10, 24);
                }
                if let Some(tw) = args["tab_width"].as_u64() {
                    current.tab_width = (tw as u32).clamp(1, 8);
                }
                if let Some(b) = args["show_whitespace_glyphs"].as_bool() {
                    current.show_whitespace_glyphs = b;
                }
                if let Some(b) = args["syntax_highlighting"].as_bool() {
                    current.syntax_highlighting = b;
                }
                if let Some(b) = args["auto_jump_first_diff"].as_bool() {
                    current.auto_jump_first_diff = b;
                }
                if let Some(b) = args["wrap_around_navigation"].as_bool() {
                    current.wrap_around_navigation = b;
                }
                if let Some(b) = args["confirm_before_exit_dirty"].as_bool() {
                    current.confirm_before_exit_dirty = b;
                }
                if let Some(globs) = args["folder_exclude_globs"].as_array() {
                    current.folder_exclude_globs = globs
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                let updated = self.update_user_preferences(current);
                Ok(json!(updated))
            }
            "reset_user_preferences" => {
                let def = UserPreferences::default();
                let updated = self.update_user_preferences(def);
                Ok(json!(updated))
            }
            "install_git_integration" => {
                let exe = std::env::current_exe()
                    .unwrap_or_else(|_| PathBuf::from("fcompare"))
                    .to_string_lossy()
                    .replace('\\', "/");
                let mut stripped = exe.clone();
                if let Some(s) = stripped.strip_prefix(r"\\?\") {
                    stripped = s.to_string();
                }
                let diff_cmd = format!("\"{stripped}\" -ro1 \"$LOCAL\" \"$REMOTE\"");
                let merge_cmd = format!("\"{stripped}\" -automerge -reviewconflicts \"$LOCAL\" \"$REMOTE\" \"$BASE\" \"$MERGED\"");
                
                let commands: &[(&str, &str)] = &[
                    ("diff.tool", "bc"),
                    ("difftool.prompt", "false"),
                    ("difftool.trustExitCode", "true"),
                    ("difftool.bc.path", &stripped),
                    ("difftool.bc.trustExitCode", "true"),
                    ("difftool.bc3.path", &stripped),
                    ("difftool.bc3.trustExitCode", "true"),
                    ("difftool.bc4.path", &stripped),
                    ("difftool.bc4.trustExitCode", "true"),
                    ("difftool.freecompare.cmd", &diff_cmd),
                    ("difftool.freecompare.trustExitCode", "true"),
                    ("merge.tool", "bc"),
                    ("mergetool.prompt", "false"),
                    ("mergetool.bc.path", &stripped),
                    ("mergetool.bc.trustExitCode", "true"),
                    ("mergetool.bc3.path", &stripped),
                    ("mergetool.bc3.trustExitCode", "true"),
                    ("mergetool.bc4.path", &stripped),
                    ("mergetool.bc4.trustExitCode", "true"),
                    ("mergetool.freecompare.cmd", &merge_cmd),
                    ("mergetool.freecompare.trustExitCode", "true"),
                ];
                let mut scope = "--global";
                if std::process::Command::new("git")
                    .args(["config", "--global", "diff.tool", "bc"])
                    .status()
                    .map(|s| !s.success())
                    .unwrap_or(true)
                {
                    scope = "--local";
                }
                for (k, v) in commands {
                    let _ = std::process::Command::new("git").args(["config", scope, k, v]).status();
                }
                Ok(json!({ "success": true, "scope": scope, "exe": stripped }))
            }
            "list_local_dir" => {
                let dir_path = args["dir_path"].as_str();
                let site_id = args["site_id"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let explicit_opts = SftpConnectOptions {
                    uri: dir_path.map(|s| s.to_string()),
                    password: args["password"].as_str().map(|s| s.to_string()),
                    private_key_path: args["private_key_path"]
                        .as_str()
                        .map(|s| s.to_string()),
                    passphrase: args["passphrase"].as_str().map(|s| s.to_string()),
                    ..Default::default()
                };
                let sftp_opts: Option<SftpConnectOptions> =
                    if let Some(sid) = site_id {
                        Some(self.sftp_sites.build_connect_options(sid, Some(&explicit_opts))?)
                    } else if dir_path.is_some_and(is_sftp_uri)
                        && (explicit_opts.password.is_some()
                            || explicit_opts.private_key_path.is_some()
                            || explicit_opts.passphrase.is_some())
                    {
                        Some(explicit_opts)
                    } else {
                        None
                    };
                let res = self.list_dir_with_options(dir_path, sftp_opts.as_ref())?;
                Ok(json!(res))
            }
            "list_ssh_config_hosts" => {
                let hosts = self.list_ssh_config_hosts();
                Ok(json!({ "hosts": hosts }))
            }
            "list_sftp_sites" => {
                let sites = self.list_sftp_sites();
                Ok(json!({ "sites": sites }))
            }
            "save_sftp_site" => {
                let input: SaveSftpSiteInput = serde_json::from_value(args.clone())
                    .map_err(|e| format!("无效的 SFTP 站点参数: {e}"))?;
                let site = self.save_sftp_site(input)?;
                Ok(json!({ "site": site }))
            }
            "delete_sftp_site" => {
                let id = args["id"].as_str().unwrap_or("");
                let deleted = self.delete_sftp_site(id)?;
                Ok(json!({ "deleted": deleted }))
            }
            "test_sftp_connection" => {
                let opts: SftpConnectOptions =
                    serde_json::from_value(args.clone()).unwrap_or_default();
                let effective_opts = if let Some(sid) = args["site_id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    self.sftp_sites.build_connect_options(sid, Some(&opts))?
                } else {
                    opts
                };
                let res = self.test_sftp_connection(&effective_opts)?;
                Ok(json!(res))
            }
            "read_text_file" => {
                let path = args["path"].as_str().unwrap_or("");
                let res = self.read_text_file(path)?;
                Ok(json!(res))
            }
            "write_text_file" => {
                let path = args["path"].as_str().unwrap_or("");
                let content = args["content"].as_str().unwrap_or("");
                let encoding = args["encoding"].as_str();
                let line_ending = args["line_ending"].as_str();
                self.write_text_file_with_options(path, content, encoding, line_ending)?;
                Ok(json!({ "saved": true }))
            }
            "open_two_way_files" => {
                let left_path = args["left_path"].as_str().unwrap_or("");
                let right_path = args["right_path"].as_str().unwrap_or("");
                let options: DiffOptions = serde_json::from_value(args["options"].clone())
                    .unwrap_or_default();
                let count = args["initial_row_count"].as_u64().unwrap_or(200) as usize;
                let res = self.open_two_way_files(left_path, right_path, options, count)?;
                Ok(json!(res))
            }
            "get_two_way_viewport" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let start_row = args["start_row"].as_u64().unwrap_or(0) as usize;
                let count = args["count"].as_u64().unwrap_or(100) as usize;
                let res = self.get_two_way_viewport(session_id, start_row, count)?;
                Ok(json!(res))
            }
            "merge_two_way_hunk" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let hunk_id = args["hunk_id"].as_u64().unwrap_or(0) as usize;
                let direction: MergeDirection =
                    serde_json::from_value(args["direction"].clone())
                        .map_err(|e| e.to_string())?;
                let vs = args["viewport_start"].as_u64().unwrap_or(0) as usize;
                let vc = args["viewport_count"].as_u64().unwrap_or(200) as usize;
                let (summary, slice) =
                    self.merge_two_way_hunk(session_id, hunk_id, direction, vs, vc)?;
                Ok(json!({ "summary": summary, "slice": slice }))
            }
            "update_two_way_options" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let options: DiffOptions =
                    serde_json::from_value(args["options"].clone()).unwrap_or_default();
                let vs = args["viewport_start"].as_u64().unwrap_or(0) as usize;
                let vc = args["viewport_count"].as_u64().unwrap_or(200) as usize;
                let (summary, slice) = self.update_two_way_options(session_id, options, vs, vc)?;
                Ok(json!({ "summary": summary, "slice": slice }))
            }
            "edit_two_way_line" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let is_left = args["is_left"].as_bool().unwrap_or(true);
                let line_idx = args["line_idx"].as_u64().unwrap_or(0) as usize;
                let new_content = args["new_content"].as_str().unwrap_or("").to_string();
                let vs = args["viewport_start"].as_u64().unwrap_or(0) as usize;
                let vc = args["viewport_count"].as_u64().unwrap_or(200) as usize;
                let (summary, slice) =
                    self.edit_two_way_line(session_id, is_left, line_idx, new_content, vs, vc)?;
                Ok(json!({ "summary": summary, "slice": slice }))
            }
            "undo_two_way_side" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let is_left = args["is_left"].as_bool().unwrap_or(true);
                let vs = args["viewport_start"].as_u64().unwrap_or(0) as usize;
                let vc = args["viewport_count"].as_u64().unwrap_or(200) as usize;
                let (summary, slice) = self.undo_two_way_side(session_id, is_left, vs, vc)?;
                Ok(json!({ "summary": summary, "slice": slice }))
            }
            "save_two_way_side" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let is_left = args["is_left"].as_bool().unwrap_or(true);
                let target_path = args["target_path"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let summary = self.save_two_way_side(session_id, is_left, target_path)?;
                Ok(json!(summary))
            }
            "scan_folder_diff" => {
                let left_dir = args["left_dir"].as_str().unwrap_or("");
                let right_dir = args["right_dir"].as_str().unwrap_or("");
                let options: FolderCompareOptions =
                    serde_json::from_value(args["options"].clone()).unwrap_or_default();
                let scan_id = args["scan_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res = self.scan_folder_diff_with_id(left_dir, right_dir, options, scan_id)?;
                Ok(json!(res))
            }
            "cancel_folder_scan" => {
                let scan_id = args["scan_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let cancelled = self.cancel_folder_scan(scan_id);
                Ok(json!({ "cancelled": cancelled }))
            }
            "compare_subfolder" => {
                let left_dir = args["left_dir"].as_str().unwrap_or("");
                let right_dir = args["right_dir"].as_str().unwrap_or("");
                let sub_rel = args["sub_rel"].as_str().unwrap_or("");
                let options: FolderCompareOptions =
                    serde_json::from_value(args["options"].clone()).unwrap_or_default();
                let scan_id = args["scan_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res =
                    self.compare_subfolder_with_id(left_dir, right_dir, sub_rel, options, scan_id)?;
                Ok(json!(res))
            }
            "sync_folder_item" => {
                let left_dir = args["left_dir"].as_str().unwrap_or("");
                let right_dir = args["right_dir"].as_str().unwrap_or("");
                let relative_path = args["relative_path"].as_str().unwrap_or("");
                let action: FolderSyncActionKind =
                    serde_json::from_value(args["action"].clone()).map_err(|e| e.to_string())?;
                let options: FolderCompareOptions =
                    serde_json::from_value(args["options"].clone()).unwrap_or_default();
                let res =
                    self.sync_folder_item(left_dir, right_dir, relative_path, action, options)?;
                Ok(json!(res))
            }
            "open_three_way_files" => {
                let left_path = args["left_path"].as_str().unwrap_or("");
                let base_path = args["base_path"].as_str().unwrap_or("");
                let right_path = args["right_path"].as_str().unwrap_or("");
                let output_path = args["output_path"].as_str().map(|s| s.to_string());
                let count = args["initial_row_count"].as_u64().unwrap_or(400) as usize;
                let res = self.open_three_way_files(
                    left_path,
                    base_path,
                    right_path,
                    output_path,
                    count,
                )?;
                Ok(json!(res))
            }
            "resolve_three_way_conflict" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let hunk_id = args["hunk_id"].as_u64().unwrap_or(0) as usize;
                let resolution: ConflictResolution =
                    serde_json::from_value(args["resolution"].clone())
                        .map_err(|e| e.to_string())?;
                let res = self.resolve_three_way_conflict(session_id, hunk_id, resolution)?;
                Ok(json!(res))
            }
            "save_three_way_merged" => {
                let session_id = args["session_id"].as_str().unwrap_or("");
                let target_path = args["target_path"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                self.save_three_way_merged(session_id, target_path)?;
                self.exit_code.store(exit_codes::SAME, Ordering::SeqCst);
                Ok(json!({ "saved": true }))
            }
            "set_process_exit_code" => {
                let code = args["code"].as_i64().unwrap_or(0) as i32;
                self.exit_code.store(code, Ordering::SeqCst);
                Ok(json!({ "exit_code": code }))
            }
            "resolve_submodule_diff" => {
                let left_path = args["left_path"].as_str().unwrap_or("");
                let right_path = args["right_path"].as_str().unwrap_or("");
                let rel_path = args["rel_path"].as_str().unwrap_or("");
                let parent_left_root = args["parent_left_root"].as_str().unwrap_or("");
                let parent_right_root = args["parent_right_root"].as_str().unwrap_or("");
                let repo_root_hint = args["repo_root_hint"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res = freecompare_core::resolve_submodule_diff(
                    left_path,
                    right_path,
                    rel_path,
                    parent_left_root,
                    parent_right_root,
                    repo_root_hint,
                )?;
                Ok(json!(res))
            }
            _ => Err(format!("Unknown RPC command: {cmd}")),
        }
    }
}

fn canonical_or_display(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if is_sftp_uri(&raw) {
        if let Ok(loc) = SftpLocation::parse(&raw) {
            prime_location_credentials(&loc);
            return loc.to_uri();
        }
        return raw.trim().to_string();
    }
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn file_name_label(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if is_sftp_uri(&raw) {
        if let Ok(loc) = SftpLocation::parse(&raw) {
            return loc.file_name();
        }
    }
    path.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| raw.to_string())
}
