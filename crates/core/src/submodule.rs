//! Git submodule diff materializer for `git difftool -d` (and folder comparisons).
//!
//! When `git difftool --dir-diff` encounters a modified submodule, Git writes a
//! tiny gitlink marker file (`Subproject commit <sha>` or `<sha>-dirty`) in the
//! left/right temporary directories instead of expanding the submodule's files.
//! This module detects those gitlink marker files, resolves the real submodule
//! working directory, materializes the changed files into a temporary left/right
//! directory pair (symlinking working-tree files so edits save directly to the
//! submodule), and returns the directory pair for `FolderDiffView`.

use crate::buffer::expand_path;
use crate::session::SiblingDiffFileItem;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_SUBMOD_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubprojectRef {
    pub sha: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmoduleDiffOpenResult {
    pub is_submodule: bool,
    pub left_dir: Option<String>,
    pub right_dir: Option<String>,
    pub submodule_repo_root: Option<String>,
    pub title: Option<String>,
}

impl SubmoduleDiffOpenResult {
    fn not_submodule() -> Self {
        Self {
            is_submodule: false,
            left_dir: None,
            right_dir: None,
            submodule_repo_root: None,
            title: None,
        }
    }
}

/// Parses a Git `Subproject commit <sha>[-dirty]` marker string.
pub fn parse_subproject_commit_str(text: &str) -> Option<SubprojectRef> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("Subproject commit ")?;
    let (sha, dirty) = match rest.strip_suffix("-dirty") {
        Some(s) => (s, true),
        None => (rest, false),
    };
    if sha.len() < 7 || sha.len() > 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(SubprojectRef {
        sha: sha.to_string(),
        dirty,
    })
}

fn read_subproject_commit_file(path: &Path) -> Option<SubprojectRef> {
    if path.as_os_str().is_empty() || !path.is_file() {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 256 {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    parse_subproject_commit_str(&content)
}

/// Attempts to infer the real Git repository root from symlinks inside a
/// `git difftool --dir-diff` temporary directory, falling back to `CWD`.
fn resolve_repo_root(parent_right_root: &str, repo_root_hint: Option<&str>) -> Option<PathBuf> {
    if let Some(hint) = repo_root_hint {
        let trimmed = hint.trim();
        if !trimmed.is_empty() {
            let p = expand_path(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }

    if !parent_right_root.trim().is_empty() {
        let right_root = expand_path(parent_right_root);
        if let Some(inferred) = infer_root_from_symlinks(&right_root, &right_root, 0) {
            return Some(inferred);
        }
    }

    let cwd = std::env::current_dir().ok()?;
    git_toplevel(&cwd)
}

fn infer_root_from_symlinks(root: &Path, dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 6 || !dir.is_dir() {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(target) = fs::read_link(&path) {
            if let Ok(rel) = path.strip_prefix(root) {
                if let Some(inferred) = strip_suffix_components(&target, rel) {
                    if inferred.exists() {
                        return Some(inferred);
                    }
                }
            }
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }
    for sub in subdirs {
        if let Some(found) = infer_root_from_symlinks(root, &sub, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn strip_suffix_components(full: &Path, suffix: &Path) -> Option<PathBuf> {
    let mut full_comps: Vec<_> = full.components().collect();
    let suffix_comps: Vec<_> = suffix.components().collect();
    if suffix_comps.is_empty() || full_comps.len() < suffix_comps.len() {
        return None;
    }
    let split_idx = full_comps.len() - suffix_comps.len();
    if full_comps[split_idx..] == suffix_comps[..] {
        full_comps.truncate(split_idx);
        Some(full_comps.into_iter().collect())
    } else {
        None
    }
}

fn git_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = git_cmd(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

fn is_git_worktree(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    git_cmd(dir)
        .args(["rev-parse", "--git-dir"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn is_zero_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

fn is_repo_dirty(dir: &Path) -> bool {
    git_cmd(dir)
        .args(["status", "--porcelain"])
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

fn resolve_head_sha(dir: &Path) -> Option<String> {
    let out = git_cmd(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn materialize_blob(repo_dir: &Path, blob_sha: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let out = git_cmd(repo_dir)
        .args(["cat-file", "blob", blob_sha])
        .output()
        .map_err(|e| format!("Failed to run git cat-file: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git cat-file blob {blob_sha} failed: {stderr}"));
    }
    fs::write(dest, &out.stdout).map_err(|e| e.to_string())
}

fn link_or_copy_worktree_file(src: &Path, dest: &Path) -> Result<(), String> {
    if !src.exists() {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dest).is_ok() {
            return Ok(());
        }
    }
    fs::copy(src, dest)
        .map(|_| ())
        .map_err(|e| format!("Failed to copy worktree file {}: {e}", src.display()))
}

fn write_gitlink_marker(dest: &Path, sha: &str, dirty: bool) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let suffix = if dirty { "-dirty" } else { "" };
    fs::write(dest, format!("Subproject commit {sha}{suffix}\n")).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawDiffRecord<'a> {
    src_mode: &'a str,
    dst_mode: &'a str,
    src_sha: &'a str,
    dst_sha: &'a str,
    status: &'a str,
    path1: &'a str,
    path2: Option<&'a str>,
}

fn parse_raw_diff_z(bytes: &[u8]) -> Vec<RawDiffRecord<'_>> {
    let mut records = Vec::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(header_bytes) = parts.next() {
        if header_bytes.is_empty() {
            continue;
        }
        let Ok(header) = std::str::from_utf8(header_bytes) else {
            continue;
        };
        let Some(rest) = header.strip_prefix(':') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let (Some(src_mode), Some(dst_mode), Some(src_sha), Some(dst_sha), Some(status)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let Some(path1_bytes) = parts.next() else {
            break;
        };
        let Ok(path1) = std::str::from_utf8(path1_bytes) else {
            continue;
        };
        let path2 = if status.starts_with('R') || status.starts_with('C') {
            parts.next().and_then(|b| std::str::from_utf8(b).ok())
        } else {
            None
        };
        records.push(RawDiffRecord {
            src_mode,
            dst_mode,
            src_sha,
            dst_sha,
            status,
            path1,
            path2,
        });
    }
    records
}

fn materialize_tree_at_commit(
    repo_dir: &Path,
    sha: &str,
    out_dir: &Path,
) -> Result<(), String> {
    let out = git_cmd(repo_dir)
        .args(["ls-tree", "-r", "-z", sha])
        .output()
        .map_err(|e| format!("Failed to run git ls-tree: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git ls-tree {sha} failed: {stderr}"));
    }
    for entry in out.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((meta, rel_path)) = s.split_once('\t') else {
            continue;
        };
        let mut meta_parts = meta.split_whitespace();
        let mode = meta_parts.next().unwrap_or("");
        let _kind = meta_parts.next().unwrap_or("");
        let obj_sha = meta_parts.next().unwrap_or("");
        if mode == "160000" {
            write_gitlink_marker(&out_dir.join(rel_path), obj_sha, false)?;
        } else if !obj_sha.is_empty() {
            materialize_blob(repo_dir, obj_sha, &out_dir.join(rel_path))?;
        }
    }
    Ok(())
}

fn materialize_tree_at_worktree(
    repo_dir: &Path,
    is_worktree: bool,
    sha: &str,
    out_dir: &Path,
) -> Result<(), String> {
    if is_worktree {
        let out = git_cmd(repo_dir)
            .args(["ls-files", "-z"])
            .output()
            .map_err(|e| format!("Failed to run git ls-files: {e}"))?;
        if out.status.success() {
            for entry in out.stdout.split(|&b| b == 0) {
                if entry.is_empty() {
                    continue;
                }
                if let Ok(rel_path) = std::str::from_utf8(entry) {
                    link_or_copy_worktree_file(&repo_dir.join(rel_path), &out_dir.join(rel_path))?;
                }
            }
        }
        add_untracked_worktree_files(repo_dir, out_dir)?;
        Ok(())
    } else {
        materialize_tree_at_commit(repo_dir, sha, out_dir)
    }
}

fn add_untracked_worktree_files(repo_dir: &Path, right_dir: &Path) -> Result<(), String> {
    let out = git_cmd(repo_dir)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
        .map_err(|e| format!("Failed to run git ls-files: {e}"))?;
    if !out.status.success() {
        return Ok(());
    }
    for entry in out.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(rel_path) = std::str::from_utf8(entry) else {
            continue;
        };
        link_or_copy_worktree_file(&repo_dir.join(rel_path), &right_dir.join(rel_path))?;
    }
    Ok(())
}

/// Checks whether `(left_path, right_path)` represents a Git submodule gitlink pair
/// (e.g. from `git difftool -d`). If so, materializes the submodule's changed files
/// into a temporary left/right directory pair for `FolderDiffView`.
pub fn resolve_submodule_diff(
    left_path: &str,
    right_path: &str,
    rel_path: &str,
    parent_left_root: &str,
    parent_right_root: &str,
    repo_root_hint: Option<&str>,
) -> Result<SubmoduleDiffOpenResult, String> {
    let _ = parent_left_root;
    let left_trimmed = left_path.trim();
    let right_trimmed = right_path.trim();

    let left_ref = if left_trimmed.is_empty() {
        None
    } else {
        read_subproject_commit_file(&expand_path(left_trimmed))
    };
    let right_ref = if right_trimmed.is_empty() {
        None
    } else {
        read_subproject_commit_file(&expand_path(right_trimmed))
    };

    // Only treat as a submodule if every non-empty side is a valid `Subproject commit ...` marker
    if left_ref.is_none() && right_ref.is_none() {
        return Ok(SubmoduleDiffOpenResult::not_submodule());
    }
    if !left_trimmed.is_empty() && left_ref.is_none() {
        return Ok(SubmoduleDiffOpenResult::not_submodule());
    }
    if !right_trimmed.is_empty() && right_ref.is_none() {
        return Ok(SubmoduleDiffOpenResult::not_submodule());
    }

    let repo_root = resolve_repo_root(parent_right_root, repo_root_hint)
        .ok_or_else(|| "无法定位子模块所属的 Git 仓库根目录".to_string())?;
    let submodule_dir = repo_root.join(rel_path);
    if !is_git_worktree(&submodule_dir) {
        return Err(format!(
            "子模块目录未初始化或不存在: {}",
            submodule_dir.display()
        ));
    }

    let unique_id = NEXT_SUBMOD_ID.fetch_add(1, Ordering::Relaxed);
    let temp_root = std::env::temp_dir().join(format!(
        "freecompare-submod-{}-{}",
        std::process::id(),
        unique_id
    ));
    let temp_left = temp_root.join("left");
    let temp_right = temp_root.join("right");
    fs::create_dir_all(&temp_left).map_err(|e| e.to_string())?;
    fs::create_dir_all(&temp_right).map_err(|e| e.to_string())?;

    match (left_ref, right_ref) {
        (Some(l), Some(r)) => {
            let right_is_worktree = r.dirty || is_zero_sha(&r.sha);
            if is_zero_sha(&l.sha) {
                materialize_tree_at_worktree(&submodule_dir, right_is_worktree, &r.sha, &temp_right)?;
            } else {
                let mut cmd = git_cmd(&submodule_dir);
                cmd.args(["diff", "--raw", "-z", &l.sha]);
                if !right_is_worktree {
                    cmd.arg(&r.sha);
                }
                let out = cmd
                    .output()
                    .map_err(|e| format!("Failed to run git diff in submodule: {e}"))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    return Err(format!("git diff in submodule failed: {stderr}"));
                }

                let records = parse_raw_diff_z(&out.stdout);
                for rec in records {
                    let right_rel = rec.path2.unwrap_or(rec.path1);
                    if rec.src_mode != "000000" {
                        if rec.src_mode == "160000" {
                            write_gitlink_marker(&temp_left.join(rec.path1), rec.src_sha, false)?;
                        } else {
                            materialize_blob(
                                &submodule_dir,
                                rec.src_sha,
                                &temp_left.join(rec.path1),
                            )?;
                        }
                    }
                    if rec.dst_mode != "000000" {
                        if rec.dst_mode == "160000" {
                            let nested_dir = submodule_dir.join(right_rel);
                            let nested_dirty =
                                right_is_worktree && is_repo_dirty(&nested_dir);
                            let resolved_sha = if is_zero_sha(rec.dst_sha) {
                                resolve_head_sha(&nested_dir)
                                    .unwrap_or_else(|| rec.dst_sha.to_string())
                            } else {
                                rec.dst_sha.to_string()
                            };
                            write_gitlink_marker(
                                &temp_right.join(right_rel),
                                &resolved_sha,
                                nested_dirty,
                            )?;
                        } else if right_is_worktree {
                            link_or_copy_worktree_file(
                                &submodule_dir.join(right_rel),
                                &temp_right.join(right_rel),
                            )?;
                        } else {
                            materialize_blob(
                                &submodule_dir,
                                rec.dst_sha,
                                &temp_right.join(right_rel),
                            )?;
                        }
                    }
                }
                if right_is_worktree {
                    add_untracked_worktree_files(&submodule_dir, &temp_right)?;
                }
            }
        }
        (None, Some(r)) => {
            let right_is_worktree = r.dirty || is_zero_sha(&r.sha);
            materialize_tree_at_worktree(&submodule_dir, right_is_worktree, &r.sha, &temp_right)?;
        }
        (Some(l), None) => {
            materialize_tree_at_commit(&submodule_dir, &l.sha, &temp_left)?;
        }
        (None, None) => unreachable!(),
    }

    Ok(SubmoduleDiffOpenResult {
        is_submodule: true,
        left_dir: Some(temp_left.to_string_lossy().to_string()),
        right_dir: Some(temp_right.to_string_lossy().to_string()),
        submodule_repo_root: Some(submodule_dir.to_string_lossy().to_string()),
        title: Some(rel_path.to_string()),
    })
}

/// Returns `true` when either path looks like a `git difftool --dir-diff` temporary root.
pub fn is_git_difftool_dir_pair(left: &str, right: &str) -> bool {
    let l_norm = left.replace('\\', "/");
    let r_norm = right.replace('\\', "/");
    l_norm.contains("/git-difftool.") || r_norm.contains("/git-difftool.")
}

fn collect_relative_files_in_dir(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        // Follow symlinks to distinguish directory symlinks from file symlinks
        let is_dir = fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
        if is_dir {
            collect_relative_files_in_dir(base, &path, out);
        } else if let Ok(rel) = path.strip_prefix(base) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if !rel_str.is_empty() {
                out.insert(rel_str);
            }
        }
    }
}

fn collect_dir_pair_flattened(
    left_base: &Path,
    right_base: &Path,
    prefix: &str,
    repo_root_hint: Option<&str>,
    out: &mut Vec<SiblingDiffFileItem>,
) {
    let mut rel_paths = BTreeSet::new();
    collect_relative_files_in_dir(left_base, left_base, &mut rel_paths);
    collect_relative_files_in_dir(right_base, right_base, &mut rel_paths);

    let left_base_str = left_base.to_string_lossy().to_string();
    let right_base_str = right_base.to_string_lossy().to_string();

    for rel in rel_paths {
        let l_path = left_base.join(&rel);
        let r_path = right_base.join(&rel);
        let l_exists = l_path.exists() || l_path.is_symlink();
        let r_exists = r_path.exists() || r_path.is_symlink();
        let l_str = if l_exists {
            l_path.to_string_lossy().to_string()
        } else {
            String::new()
        };
        let r_str = if r_exists {
            r_path.to_string_lossy().to_string()
        } else {
            String::new()
        };
        let full_rel = if prefix.is_empty() {
            rel.clone()
        } else {
            format!("{prefix}/{rel}")
        };

        if let Ok(sub_res) = resolve_submodule_diff(
            &l_str,
            &r_str,
            &rel,
            &left_base_str,
            &right_base_str,
            repo_root_hint,
        ) {
            if sub_res.is_submodule {
                if let (Some(sub_l), Some(sub_r)) = (sub_res.left_dir, sub_res.right_dir) {
                    collect_dir_pair_flattened(
                        Path::new(&sub_l),
                        Path::new(&sub_r),
                        &full_rel,
                        sub_res.submodule_repo_root.as_deref(),
                        out,
                    );
                }
                continue;
            }
        }

        let status = match (l_exists, r_exists) {
            (true, true) => "modified",
            (true, false) => "left_only",
            (false, true) => "right_only",
            (false, false) => continue,
        };

        out.push(SiblingDiffFileItem {
            relative_path: full_rel,
            left_full_path: l_str,
            right_full_path: r_str,
            status: status.to_string(),
        });
    }
}

/// Flattens a `git difftool -d` left/right directory pair into a unified list of
/// changed files across the superproject and all modified/dirty submodules.
pub fn collect_git_difftool_flattened_files(
    left_root: &str,
    right_root: &str,
) -> Vec<SiblingDiffFileItem> {
    collect_git_difftool_flattened_files_with_root(left_root, right_root, None)
}

fn collect_git_difftool_flattened_files_with_root(
    left_root: &str,
    right_root: &str,
    repo_root_hint: Option<&str>,
) -> Vec<SiblingDiffFileItem> {
    let left_base = expand_path(left_root);
    let right_base = expand_path(right_root);
    let mut out = Vec::new();
    collect_dir_pair_flattened(&left_base, &right_base, "", repo_root_hint, &mut out);
    out
}

/// Removes a temporary directory previously created by `resolve_submodule_diff` (best-effort).
pub fn cleanup_temp_dir(path: &Path) -> io::Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("failed to invoke git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("failed to invoke git");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn test_parse_subproject_commit_str() {
        let clean = parse_subproject_commit_str(
            "Subproject commit 0123456789abcdef0123456789abcdef01234567\n",
        );
        assert_eq!(
            clean,
            Some(SubprojectRef {
                sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                dirty: false
            })
        );

        let dirty = parse_subproject_commit_str(
            "Subproject commit 0123456789abcdef0123456789abcdef01234567-dirty",
        );
        assert_eq!(
            dirty,
            Some(SubprojectRef {
                sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                dirty: true
            })
        );

        assert_eq!(parse_subproject_commit_str("hello world"), None);
        assert_eq!(parse_subproject_commit_str("Subproject commit nothex!"), None);
    }

    #[test]
    fn test_resolve_submodule_diff_ignores_regular_files() {
        let tmp = std::env::temp_dir().join(format!("fc-submod-reg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let left = tmp.join("a.txt");
        let right = tmp.join("b.txt");
        fs::write(&left, "normal file content\n").unwrap();
        fs::write(&right, "normal file content 2\n").unwrap();

        let res = resolve_submodule_diff(
            &left.to_string_lossy(),
            &right.to_string_lossy(),
            "a.txt",
            &tmp.to_string_lossy(),
            &tmp.to_string_lossy(),
            None,
        )
        .unwrap();
        assert!(!res.is_submodule);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_submodule_diff_commits_and_dirty_worktree() {
        let tmp = std::env::temp_dir().join(format!("fc-submod-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sub_origin = tmp.join("sub-origin");
        let super_repo = tmp.join("super");
        let diff_left = tmp.join("difftool-left");
        let diff_right = tmp.join("difftool-right");
        fs::create_dir_all(&sub_origin).unwrap();
        fs::create_dir_all(&super_repo).unwrap();
        fs::create_dir_all(&diff_left).unwrap();
        fs::create_dir_all(&diff_right).unwrap();

        // 1. Create submodule origin repo with 2 commits
        run_git(&sub_origin, &["init"]);
        run_git(&sub_origin, &["config", "user.email", "test@example.com"]);
        run_git(&sub_origin, &["config", "user.name", "Test"]);
        fs::write(sub_origin.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        run_git(&sub_origin, &["add", "lib.rs"]);
        run_git(&sub_origin, &["commit", "-m", "v1"]);
        let sha1 = git_stdout(&sub_origin, &["rev-parse", "HEAD"]);

        fs::write(sub_origin.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        fs::write(sub_origin.join("added.txt"), "new file\n").unwrap();
        run_git(&sub_origin, &["add", "lib.rs", "added.txt"]);
        run_git(&sub_origin, &["commit", "-m", "v2"]);
        let sha2 = git_stdout(&sub_origin, &["rev-parse", "HEAD"]);

        // 2. Create superproject and add submodule at sha1, then update to sha2
        run_git(&super_repo, &["init"]);
        run_git(&super_repo, &["config", "user.email", "test@example.com"]);
        run_git(&super_repo, &["config", "user.name", "Test"]);
        fs::write(super_repo.join("README.md"), "super\n").unwrap();
        run_git(&super_repo, &["add", "README.md"]);
        run_git(&super_repo, &["commit", "-m", "init"]);
        run_git(
            &super_repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &sub_origin.to_string_lossy(),
                "vendor/sub",
            ],
        );
        let sub_worktree = super_repo.join("vendor/sub");
        run_git(&sub_worktree, &["checkout", &sha1]);
        run_git(&super_repo, &["add", "vendor/sub", ".gitmodules"]);
        run_git(&super_repo, &["commit", "-m", "add sub at v1"]);

        // Simulate `git difftool -d` symlink in diff_right for root repo inference on Unix.
        // On Windows, `git difftool -d` copies files and `fcompare` relies on CWD / `repo_root_hint`.
        #[cfg(unix)]
        let has_root_symlink = {
            std::os::unix::fs::symlink(
                super_repo.join("README.md"),
                diff_right.join("README.md"),
            )
            .unwrap();
            true
        };
        #[cfg(not(unix))]
        let has_root_symlink = false;

        let super_repo_str = super_repo.to_string_lossy().to_string();
        let inferred_or_hint = if has_root_symlink {
            None
        } else {
            Some(super_repo_str.as_str())
        };

        let left_marker = diff_left.join("vendor/sub");
        let right_marker = diff_right.join("vendor/sub");
        fs::create_dir_all(left_marker.parent().unwrap()).unwrap();
        fs::create_dir_all(right_marker.parent().unwrap()).unwrap();

        // Test A: commit-to-commit (sha1 -> sha2)
        fs::write(&left_marker, format!("Subproject commit {sha1}\n")).unwrap();
        fs::write(&right_marker, format!("Subproject commit {sha2}\n")).unwrap();

        // Verify `git_cmd` strips `GIT_DIR` / `GIT_WORK_TREE` inherited from `git difftool`
        let cmd = git_cmd(&sub_worktree);
        let removed_vars: Vec<_> = cmd
            .get_envs()
            .filter_map(|(k, v)| if v.is_none() { k.to_str() } else { None })
            .collect();
        assert!(removed_vars.contains(&"GIT_DIR"));
        assert!(removed_vars.contains(&"GIT_WORK_TREE"));

        let res_clean = resolve_submodule_diff(
            &left_marker.to_string_lossy(),
            &right_marker.to_string_lossy(),
            "vendor/sub",
            &diff_left.to_string_lossy(),
            &diff_right.to_string_lossy(),
            Some(&super_repo.to_string_lossy()),
        )
        .unwrap();
        assert!(res_clean.is_submodule);
        let l_dir = PathBuf::from(res_clean.left_dir.as_ref().unwrap());
        let r_dir = PathBuf::from(res_clean.right_dir.as_ref().unwrap());
        assert_eq!(
            fs::read_to_string(l_dir.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 1 }\n"
        );
        assert_eq!(
            fs::read_to_string(r_dir.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 2 }\n"
        );
        assert_eq!(
            fs::read_to_string(r_dir.join("added.txt")).unwrap(),
            "new file\n"
        );
        assert!(!l_dir.join("added.txt").exists());
        let _ = cleanup_temp_dir(l_dir.parent().unwrap());

        // Test B: dirty working tree in submodule (including untracked file)
        fs::write(sub_worktree.join("lib.rs"), "pub fn v() -> i32 { 99 }\n").unwrap();
        fs::write(sub_worktree.join("untracked.txt"), "untracked\n").unwrap();
        fs::write(&right_marker, format!("Subproject commit {sha1}-dirty\n")).unwrap();

        let res_dirty = resolve_submodule_diff(
            &left_marker.to_string_lossy(),
            &right_marker.to_string_lossy(),
            "vendor/sub",
            &diff_left.to_string_lossy(),
            &diff_right.to_string_lossy(),
            inferred_or_hint,
        )
        .unwrap();
        assert!(res_dirty.is_submodule);
        let l_dir_d = PathBuf::from(res_dirty.left_dir.as_ref().unwrap());
        let r_dir_d = PathBuf::from(res_dirty.right_dir.as_ref().unwrap());
        assert_eq!(
            fs::read_to_string(r_dir_d.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 99 }\n"
        );
        assert_eq!(
            fs::read_to_string(r_dir_d.join("untracked.txt")).unwrap(),
            "untracked\n"
        );

        let _ = cleanup_temp_dir(l_dir_d.parent().unwrap());

        // Test C: `git difftool -d` all-zero right SHA (`0000...`) for working tree
        let zero_sha = "0000000000000000000000000000000000000000";
        fs::write(&right_marker, format!("Subproject commit {zero_sha}\n")).unwrap();
        let res_zero = resolve_submodule_diff(
            &left_marker.to_string_lossy(),
            &right_marker.to_string_lossy(),
            "vendor/sub",
            &diff_left.to_string_lossy(),
            &diff_right.to_string_lossy(),
            inferred_or_hint,
        )
        .unwrap();
        assert!(res_zero.is_submodule);
        let l_dir_z = PathBuf::from(res_zero.left_dir.as_ref().unwrap());
        let r_dir_z = PathBuf::from(res_zero.right_dir.as_ref().unwrap());
        assert_eq!(
            fs::read_to_string(r_dir_z.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 99 }\n"
        );
        let _ = cleanup_temp_dir(l_dir_z.parent().unwrap());

        // Test D: `collect_git_difftool_flattened_files` flattens regular files + submodule files
        fs::write(diff_left.join("README.md"), "super old\n").unwrap();
        fs::write(&right_marker, format!("Subproject commit {sha2}\n")).unwrap();
        let flattened = if has_root_symlink {
            collect_git_difftool_flattened_files(
                &diff_left.to_string_lossy(),
                &diff_right.to_string_lossy(),
            )
        } else {
            collect_git_difftool_flattened_files_with_root(
                &diff_left.to_string_lossy(),
                &diff_right.to_string_lossy(),
                Some(&super_repo_str),
            )
        };
        let rels: Vec<_> = flattened.iter().map(|i| i.relative_path.as_str()).collect();
        assert_eq!(rels, vec!["README.md", "vendor/sub/added.txt", "vendor/sub/lib.rs"]);
        assert_eq!(flattened[1].status, "right_only");
        assert_eq!(flattened[2].status, "modified");

        // Also cover explicit `repo_root_hint` on all platforms (including Unix CI)
        let flattened_hint = collect_git_difftool_flattened_files_with_root(
            &diff_left.to_string_lossy(),
            &diff_right.to_string_lossy(),
            Some(&super_repo_str),
        );
        let rels_hint: Vec<_> = flattened_hint.iter().map(|i| i.relative_path.as_str()).collect();
        assert_eq!(rels_hint, vec!["README.md", "vendor/sub/added.txt", "vendor/sub/lib.rs"]);

        let _ = fs::remove_dir_all(&tmp);
    }
}
