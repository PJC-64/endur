use git2::{BranchType, DiffOptions, Error, IndexAddOption, Repository, Signature};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::cache;
use crate::config::Config;

#[derive(Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct CaptureStatus {
    pub endur_branch: String,
    pub commit_hash: String,
    pub base_hash: String,
}

impl fmt::Display for CaptureStatus {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "endur: {}, commit_hash: {}, base: {}",
            self.endur_branch, self.commit_hash, self.base_hash
        )
    }
}

pub fn is_repo(path: &Path) -> bool {
    Repository::open(path).is_ok()
}

pub fn capture(path: &Path) -> Result<Option<CaptureStatus>, Error> {
    let repo = Repository::open(path)?;
    let head = repo.head()?.peel_to_commit()?;
    let message = "endur auto-backup";

    // status check
    if repo.statuses(None)?.is_empty() {
        return Ok(None);
    }

    let branch_name = format!("endur/{}", head.id());
    let branch_commit = match repo.find_branch(&branch_name, BranchType::Local) {
        Ok(mut branch) => {
            match branch.get().peel_to_commit() {
                Ok(commit) if commit.id() != head.id() => Some(commit),
                _ => {
                    // Endur branch exists but no endur commit on it – clean up.
                    branch.delete()?;
                    None
                }
            }
        }
        Err(_) => None,
    };
    let parent_commit = branch_commit.as_ref().unwrap_or(&head);

    // tree
    let index_path = repo.path().join("endur_index");
    let mut index = git2::Index::open(&index_path)?;
    index.read_tree(&parent_commit.tree()?)?;
    repo.set_index(&mut index)?;
    index.add_all(["*"].iter(), IndexAddOption::DEFAULT, None)?;
    index.write()?;

    let dirty_diff = repo.diff_tree_to_index(
        Some(&parent_commit.tree()?),
        Some(&index),
        Some(DiffOptions::new().include_untracked(true)),
    )?;
    if dirty_diff.deltas().len() == 0 {
        return Ok(None);
    }

    let tree_oid = index.write_tree()?;
    let tree = repo.find_tree(tree_oid)?;
    if repo.find_branch(&branch_name, BranchType::Local).is_err() {
        repo.branch(branch_name.as_str(), &head, false)?;
    }

    let endur_cfg = Config::load_or_err().ok();
    let committer = Signature::now(
        &get_git_author(&repo, endur_cfg.as_ref()),
        &get_git_email(&repo, endur_cfg.as_ref()),
    )?;
    let oid = repo.commit(
        Some(&format!("refs/heads/{}", branch_name)),
        &committer,
        &committer,
        message,
        &tree,
        &[parent_commit],
    )?;

    let files_changed = dirty_diff.deltas().len();
    let status = CaptureStatus {
        endur_branch: branch_name,
        commit_hash: oid.to_string(),
        base_hash: head.id().to_string(),
    };

    // Keep the SQLite cache warm: insert the freshly-created snapshot.
    let snap_ts = repo
        .find_commit(oid)
        .map(|c| c.time().seconds())
        .unwrap_or(0);
    let new_snap = SnapshotInfo {
        commit_hash: status.commit_hash.clone(),
        base_hash: status.base_hash.clone(),
        timestamp: snap_ts,
        message: message.to_string(),
        files_changed,
    };
    if let Some(mut conn) = cache::open() {
        cache::upsert_snapshots(&mut conn, path, &[new_snap]);
    }

    Ok(Some(status))
}

fn get_git_author(repo: &Repository, endur_cfg: Option<&Config>) -> String {
    if let Some(value) = endur_cfg.and_then(|c| c.commit_author.as_deref()) {
        return value.to_string();
    }

    if !endur_cfg
        .map(|c| c.commit_exclude_git_config)
        .unwrap_or(false)
    {
        if let Ok(git_cfg) = repo.config() {
            if let Ok(value) = git_cfg.get_string("user.name") {
                return value;
            }
        }
    }

    "endur".to_string()
}

fn get_git_email(repo: &Repository, endur_cfg: Option<&Config>) -> String {
    if let Some(value) = endur_cfg.and_then(|c| c.commit_email.as_deref()) {
        return value.to_string();
    }

    if !endur_cfg
        .map(|c| c.commit_exclude_git_config)
        .unwrap_or(false)
    {
        if let Ok(git_cfg) = repo.config() {
            if let Ok(value) = git_cfg.get_string("user.email") {
                return value;
            }
        }
    }

    "endur@github.io".to_string()
}

#[derive(Debug, Serialize, Deserialize, Eq, PartialEq, Clone)]
pub struct SnapshotInfo {
    pub commit_hash: String,
    pub base_hash: String,
    pub timestamp: i64,
    pub message: String,
    pub files_changed: usize,
}

/// Walk all `endur/*` branches and collect snapshot commits directly from Git.
///
/// This is the authoritative (slow) path used to populate the cache on first
/// call.  Results are sorted newest-first.
fn walk_git_snapshots(path: &Path) -> Result<Vec<SnapshotInfo>, Error> {
    let repo = Repository::open(path)?;
    let mut snapshots = Vec::new();

    if let Ok(branches) = repo.branches(Some(BranchType::Local)) {
        for (branch, _) in branches.flatten() {
            if let Ok(Some(name_str)) = branch.name() {
                if name_str.starts_with("endur/") {
                    if let Some(target) = branch.get().target() {
                        if let Ok(mut revwalk) = repo.revwalk() {
                            if revwalk.push(target).is_ok() {
                                for oid in revwalk.flatten() {
                                    if let Ok(commit) = repo.find_commit(oid) {
                                        if commit.summary() == Some("endur auto-backup") {
                                            let parent_hash = if commit.parent_count() > 0 {
                                                commit
                                                    .parent_id(0)
                                                    .map(|id| id.to_string())
                                                    .unwrap_or_default()
                                            } else {
                                                "".to_string()
                                            };

                                            let mut files_changed = 0;
                                            if commit.parent_count() > 0 {
                                                if let Ok(parent) = commit.parent(0) {
                                                    if let Ok(diff) = repo.diff_tree_to_tree(
                                                        Some(&parent.tree()?),
                                                        Some(&commit.tree()?),
                                                        None,
                                                    ) {
                                                        files_changed = diff.deltas().len();
                                                    }
                                                }
                                            }

                                            snapshots.push(SnapshotInfo {
                                                commit_hash: oid.to_string(),
                                                base_hash: parent_hash,
                                                timestamp: commit.time().seconds(),
                                                message: commit.summary().unwrap_or("").to_string(),
                                                files_changed,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Sort by timestamp descending
    snapshots.sort_by_key(|s| std::cmp::Reverse(s.timestamp));
    Ok(snapshots)
}

/// List snapshots for the repository at `path`.
///
/// # Parameters
/// * `path`     – Path to the Git repository root.
/// * `show_all` – When `false` (the default), only snapshots taken **after**
///   the most recent formal commit are returned (i.e. `base_hash == HEAD`).
///   When `true`, all historical Endur snapshots are returned.
///
/// Results are served from the SQLite cache when available; on a cold start
/// the cache is transparently populated from a full Git history walk.
pub fn list_snapshots(path: &Path, show_all: bool) -> Result<Vec<SnapshotInfo>, Error> {
    let canonical = cache::normalize_repo_path(path);
    let path = canonical.as_path();
    let repo = Repository::open(path).ok();

    // Determine the current HEAD hash for filtering.
    let head_hash: Option<String> = repo.as_ref().and_then(|r| {
        r.head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .map(|c| c.id().to_string())
    });

    // Try the SQLite cache first.
    let cached = if let Some(mut conn) = cache::open() {
        if cache::has_entries(&conn, path) {
            // Cache hit – verify that every distinct base branch still exists in Git.
            let snaps = cache::get_snapshots(&conn, path);
            let is_valid = if let Some(ref list) = snaps {
                if list.is_empty() {
                    true // Empty cache is valid
                } else if let Some(ref r) = repo {
                    let mut checked = std::collections::HashSet::new();
                    list.iter().all(|snap| {
                        if !checked.insert(snap.base_hash.as_str()) {
                            return true;
                        }
                        let branch_name = format!("endur/{}", snap.base_hash);
                        r.find_branch(&branch_name, git2::BranchType::Local).is_ok()
                    })
                } else {
                    false
                }
            } else {
                false
            };

            if is_valid {
                snaps
            } else {
                // Cache is stale – evict this repo and trigger a cold walk to refresh.
                cache::evict_repo(&conn, path);
                let snaps = walk_git_snapshots(path)?;
                cache::upsert_snapshots(&mut conn, path, &snaps);
                Some(snaps)
            }
        } else {
            // Cache cold – full Git walk then populate.
            let snaps = walk_git_snapshots(path)?;
            cache::upsert_snapshots(&mut conn, path, &snaps);
            Some(snaps)
        }
    } else {
        None
    };

    // Transparent fallback when the cache is unavailable.
    let mut snapshots = match cached {
        Some(s) => s,
        None => walk_git_snapshots(path)?,
    };

    // Apply HEAD filter unless show_all was requested.
    if !show_all {
        if let Some(ref head) = head_hash {
            snapshots.retain(|s| &s.base_hash == head);
        }
    }

    Ok(snapshots)
}

pub fn restore(
    path: &Path,
    commit_hash: &str,
    files: Option<&[String]>,
) -> Result<Vec<(char, String)>, Error> {
    let repo = Repository::open(path)?;
    let oid = git2::Oid::from_str(commit_hash)?;
    let commit = repo.find_commit(oid)?;

    // Normalize requested file paths to be relative to the repository working directory
    let repo_root = repo.workdir().unwrap_or(path);
    let canonical_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let normalized_files: Option<Vec<PathBuf>> = files.map(|paths| {
        paths
            .iter()
            .map(|p| {
                let p_path = Path::new(p);
                if p_path.is_absolute() {
                    let canonical_p = p_path
                        .canonicalize()
                        .unwrap_or_else(|_| p_path.to_path_buf());
                    if let Ok(rel) = canonical_p.strip_prefix(&canonical_root) {
                        rel.to_path_buf()
                    } else if let Ok(rel) = p_path.strip_prefix(repo_root) {
                        rel.to_path_buf()
                    } else {
                        p_path.to_path_buf()
                    }
                } else {
                    p_path.to_path_buf()
                }
            })
            .collect()
    });

    // Compute changes that will be restored relative to current HEAD
    let mut changes = Vec::new();
    if let Ok(head_ref) = repo.head() {
        if let Ok(head_commit) = head_ref.peel_to_commit() {
            if let Ok(diff) =
                repo.diff_tree_to_tree(Some(&head_commit.tree()?), Some(&commit.tree()?), None)
            {
                for delta in diff.deltas() {
                    let status_char = match delta.status() {
                        git2::Delta::Added => 'A',
                        git2::Delta::Deleted => 'D',
                        git2::Delta::Modified => 'M',
                        git2::Delta::Renamed => 'R',
                        git2::Delta::Copied => 'C',
                        _ => 'M',
                    };
                    let path_str = delta
                        .new_file()
                        .path()
                        .or_else(|| delta.old_file().path())
                        .and_then(|p| p.to_str())
                        .unwrap_or("")
                        .to_string();

                    let should_include = if let Some(ref paths) = normalized_files {
                        paths.iter().any(|path_p| {
                            let delta_path = Path::new(&path_str);
                            delta_path == path_p || delta_path.starts_with(path_p)
                        })
                    } else {
                        true
                    };

                    if should_include {
                        changes.push((status_char, path_str));
                    }
                }
            }
        }
    }

    let mut checkout_opts = git2::build::CheckoutBuilder::new();
    checkout_opts.force();
    if let Some(ref paths) = normalized_files {
        for p in paths {
            checkout_opts.path(p);
        }
    }

    let obj = repo.find_object(oid, None)?;
    repo.checkout_tree(&obj, Some(&mut checkout_opts))?;

    Ok(changes)
}

pub fn get_snapshot_files(path: &Path, commit_hash: &str) -> Result<Vec<(char, String)>, Error> {
    let repo = Repository::open(path)?;
    let oid = git2::Oid::from_str(commit_hash)?;
    let commit = repo.find_commit(oid)?;
    let mut files = Vec::new();

    if commit.parent_count() > 0 {
        let parent = commit.parent(0)?;
        let diff = repo.diff_tree_to_tree(Some(&parent.tree()?), Some(&commit.tree()?), None)?;
        for delta in diff.deltas() {
            let status_char = match delta.status() {
                git2::Delta::Added => 'A',
                git2::Delta::Deleted => 'D',
                git2::Delta::Modified => 'M',
                git2::Delta::Renamed => 'R',
                git2::Delta::Copied => 'C',
                _ => 'M',
            };
            let path_str = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .to_string();
            files.push((status_char, path_str));
        }
    }
    Ok(files)
}

pub fn get_commit_diff(path: &Path, commit_hash: &str) -> Result<String, Error> {
    let repo = Repository::open(path)?;
    let oid = git2::Oid::from_str(commit_hash)?;
    let commit = repo.find_commit(oid)?;
    let commit_tree = commit.tree()?;
    let mut diff_text = Vec::new();
    diff_text.extend_from_slice(format!("Commit: {}\n", commit.id()).as_bytes());
    if let Some(author) = commit.author().name() {
        diff_text.extend_from_slice(format!("Author: {}\n", author).as_bytes());
    }
    if let Some(summary) = commit.summary() {
        diff_text.extend_from_slice(format!("Message: {}\n\n", summary).as_bytes());
    }

    if commit.parent_count() > 0 {
        if let Ok(parent) = commit.parent(0) {
            if let Ok(parent_tree) = parent.tree() {
                if let Ok(diff) =
                    repo.diff_tree_to_tree(Some(&parent_tree), Some(&commit_tree), None)
                {
                    let _ = diff.print(git2::DiffFormat::Patch, |_, _, line| {
                        diff_text.extend_from_slice(line.content());
                        true
                    });
                }
            }
        }
    } else if let Ok(diff) = repo.diff_tree_to_tree(None, Some(&commit_tree), None) {
        let _ = diff.print(git2::DiffFormat::Patch, |_, _, line| {
            diff_text.extend_from_slice(line.content());
            true
        });
    }

    if diff_text.is_empty() {
        return Ok("No changes in this commit.".to_string());
    }
    Ok(String::from_utf8_lossy(&diff_text).to_string())
}

pub fn get_file_diff(path: &Path, commit_hash: &str, file_path: &str) -> Result<String, Error> {
    let repo = Repository::open(path)?;
    let oid = git2::Oid::from_str(commit_hash)?;
    let commit = repo.find_commit(oid)?;
    let commit_tree = commit.tree()?;
    let mut diff_text = Vec::new();
    if commit.parent_count() > 0 {
        if let Ok(parent) = commit.parent(0) {
            if let Ok(parent_tree) = parent.tree() {
                let mut diff_opts = git2::DiffOptions::new();
                diff_opts.pathspec(file_path);
                if let Ok(diff) = repo.diff_tree_to_tree(
                    Some(&parent_tree),
                    Some(&commit_tree),
                    Some(&mut diff_opts),
                ) {
                    let _ = diff.print(git2::DiffFormat::Patch, |_, _, line| {
                        diff_text.extend_from_slice(line.content());
                        true
                    });
                }
            }
        }
    } else if let Ok(diff) = repo.diff_tree_to_tree(None, Some(&commit_tree), None) {
        let _ = diff.print(git2::DiffFormat::Patch, |_, _, line| {
            diff_text.extend_from_slice(line.content());
            true
        });
    }

    if diff_text.is_empty() {
        return Ok("No changes in this file.".to_string());
    }
    Ok(String::from_utf8_lossy(&diff_text).to_string())
}
