//! Git-native dirty set for incremental `graph warm` (DF-WARPFS-183).
//!
//! The warm parse cache is keyed by `(mtime, size)`, which is fast but not
//! *correct*: a `git pull` preserves file mtimes, so a pulled tree looks
//! "unchanged" to a stat-only check, and a mere `touch` makes an untouched
//! file look dirty. Git already maintains the authoritative content answer
//! for tracked files, so the incremental warm consults it with exactly ONE
//! `git status --porcelain` call and classifies every reported path:
//!
//! * modified (tracked content differs from the index/HEAD) → re-parse;
//! * added / untracked → hash-confirm candidate (git has no content
//!   baseline for an untracked file, so the (mtime, size) fingerprint plus
//!   a content hash decide, mirroring the non-git fallback);
//! * deleted → the edge/manifest prune pass owns it;
//! * renamed → delete of the old path + hash-confirm of the new one.
//!
//! Paths are reported by Git relative to the repository root, while warm
//! discovers files relative to the project root. When the two differ (warm
//! from a subdirectory), the set is rebased onto the project root and
//! entries outside it are ignored — a dirty path the warm cannot see must
//! never silently trust a cache entry for a different file.
//!
//! Fail-open contract: outside a git repository (or when git itself
//! fails/unavailable) this returns `None` and the caller falls back to the
//! (mtime, size) + content-hash fingerprint path — never a wedge, never a
//! false "clean".

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::parser::Language;

/// The dirty paths one `git status` call reported, relative to the project
/// root, restricted to graph-relevant (supported-extension) files.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitDirtySet {
    /// Tracked files whose content differs from the index/HEAD — must be
    /// re-parsed even when their (mtime, size) still matches the cache.
    pub modified: BTreeSet<String>,
    /// New files (staged adds and untracked) — no git content baseline, so
    /// the caller confirms them with the (mtime, size) fingerprint and a
    /// content hash before trusting the cache.
    pub added: BTreeSet<String>,
    /// Tracked files that no longer exist — the caller's prune pass must
    /// drop their rows from edges.jsonl / graph.db.
    pub deleted: BTreeSet<String>,
}

impl GitDirtySet {
    /// Whether the set of source files changed shape (a file appeared or
    /// disappeared). This is the condition under which a warm must
    /// re-resolve guessed/unresolved edges: a file that could previously
    /// only be guessed at may now resolve exactly, and an edge may point at
    /// a file that is gone.
    #[must_use]
    pub fn list_changed(&self) -> bool {
        !self.added.is_empty() || !self.deleted.is_empty()
    }

    /// Whether no graph-relevant path changed at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.modified.is_empty() && self.added.is_empty() && self.deleted.is_empty()
    }

    /// Union another dirty set into this one (all three classes).
    pub fn merge(&mut self, other: GitDirtySet) {
        self.modified.extend(other.modified);
        self.added.extend(other.added);
        self.deleted.extend(other.deleted);
    }
}

/// Whether a path is graph-relevant: a supported source extension.
///
/// `git status` also reports renames, metadata-only changes and non-source
/// files; warm only ever parsed supported extensions, so only those can be
/// dirty in a way the graph can observe.
#[must_use]
pub fn is_source_relevant(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(Language::from_extension)
        .is_some()
}

/// Classify one porcelain-v1 status line into the dirty set.
///
/// Visible for tests and reuse; `prefix` is the project-root-relative
/// prefix to strip (empty when the project root IS the repo root).
fn classify_status_line(line: &str, prefix: &str, dirty: &mut GitDirtySet) {
    // Porcelain v1: "XY <path>" (XY = two status chars), renames report
    // "XY <orig> -> <new>". Untracked entries are "?? <path>".
    let Some(rest) = line.get(3..) else {
        return;
    };
    let xy = &line[..2];
    if xy == "!!" {
        // Ignored files are never listed with --porcelain unless asked;
        // defensive skip so a future flag change cannot dirty the graph.
        return;
    }
    let strip = |p: &str| -> Option<String> {
        let p = p.trim_matches('"');
        let rebased = if prefix.is_empty() {
            PathBuf::from(p)
        } else {
            Path::new(p).strip_prefix(prefix).ok()?.to_path_buf()
        };
        let rel = rebased.to_string_lossy().replace('\\', "/");
        if rel.is_empty() {
            None
        } else {
            Some(rel)
        }
    };
    if let Some((orig, new)) = rest.split_once(" -> ") {
        // Rename: the old path is gone, the new one is an add whose content
        // git cannot confirm against the cache baseline (it may differ from
        // what the cache saw even when the blob is identical to the old
        // file's — cheap correctness beats a clever guess here).
        if let Some(orig) = strip(orig) {
            if is_source_relevant(&orig) {
                dirty.deleted.insert(orig);
            }
        }
        if let Some(new) = strip(new) {
            if is_source_relevant(&new) {
                dirty.added.insert(new);
            }
        }
        return;
    }
    let Some(rel) = strip(rest) else {
        return;
    };
    if !is_source_relevant(&rel) {
        return;
    }
    if xy.contains('?') {
        // Untracked: no index baseline exists, so this is an add that the
        // caller hash-confirms, never a trusted "modified".
        dirty.added.insert(rel);
        return;
    }
    if xy.contains('D') {
        dirty.deleted.insert(rel);
        return;
    }
    if xy.contains('A') {
        dirty.added.insert(rel);
        return;
    }
    // Anything else git reports for a tracked file (M, T, C, U, …) means the
    // content warm last saw may no longer be what is on disk.
    dirty.modified.insert(rel);
}

/// Compute the dirty set with ONE `git status --porcelain=v1
/// --untracked-files=all` call against `project_dir`.
///
/// Returns `None` (fail-open to the fingerprint fallback) when the
/// directory is not a git repository, git is unavailable, or git exits
/// non-zero. Paths are rebased from the repository root to the project
/// root; entries outside the project root are ignored.
#[must_use]
pub fn git_dirty_set(project_dir: &Path) -> Option<GitDirtySet> {
    // `git status --porcelain` reports paths relative to the repository
    // root regardless of the invocation directory, so resolve the root to
    // rebase onto the project root (two cheap git queries, one status).
    let toplevel = {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(project_dir)
            .args(["rev-parse", "--path-format=absolute", "--show-toplevel"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
    };
    let prefix = project_dir
        .strip_prefix(&toplevel)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(project_dir)
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut dirty = GitDirtySet::default();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if line.len() < 4 {
            continue;
        }
        classify_status_line(line, &prefix, &mut dirty);
    }
    Some(dirty)
}

/// Files whose content changed between two commits — the pull / commit /
/// rebase case the worktree status cannot see (a pull rewrites BOTH the
/// index and the worktree, so `git status` comes back clean while the
/// content moved under the graph). One `git diff --name-status --no-renames
/// <from> <to>` call, classified with the same A/M/D buckets as the status
/// set.
///
/// Returns `None` when git fails or the range is unreadable (e.g. the
/// built-at sha was pruned by gc) — the caller then falls back to
/// hash-confirming every stat-mismatch candidate, which is slower but
/// reaches the same correct answer.
#[must_use]
pub fn git_commit_dirty_set(project_dir: &Path, from: &str, to: &str) -> Option<GitDirtySet> {
    let toplevel = {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(project_dir)
            .args(["rev-parse", "--path-format=absolute", "--show-toplevel"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
    };
    let prefix = project_dir
        .strip_prefix(&toplevel)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(project_dir)
        .args(["diff", "--name-status", "--no-renames", from, to])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut dirty = GitDirtySet::default();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        // name-status: "<STATUS>\t<path>", status A/D/M (T and friends fold
        // into the modified bucket like the status classifier does).
        let Some((status, path)) = line.split_once('\t') else {
            continue;
        };
        let path = path.trim_matches('"');
        if path.is_empty() {
            continue;
        }
        let rebased = if prefix.is_empty() {
            PathBuf::from(path)
        } else {
            match Path::new(path).strip_prefix(&prefix) {
                Ok(rel) => rel.to_path_buf(),
                Err(_) => continue, // outside the warm root
            }
        };
        let rel = rebased.to_string_lossy().replace('\\', "/");
        if rel.is_empty() || !is_source_relevant(&rel) {
            continue;
        }
        if status.contains('D') {
            dirty.deleted.insert(rel);
        } else if status.contains('A') {
            dirty.added.insert(rel);
        } else {
            dirty.modified.insert(rel);
        }
    }
    Some(dirty)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tempdir guaranteed to sit outside any git repository (the same
    /// TMPDIR-contamination guard `freshness` tests use).
    fn outside_repo_tempdir() -> tempfile::TempDir {
        let mut roots = vec![std::env::temp_dir()];
        roots.push(std::path::PathBuf::from("/var/tmp"));
        roots.push(std::path::PathBuf::from("/tmp"));
        for base in &roots {
            if let Ok(dir) = tempfile::tempdir_in(base) {
                if crate::freshness::git_head(dir.path()).is_none() {
                    return dir;
                }
            }
        }
        panic!("no temp root outside a git repository");
    }

    /// A temp git repo with one committed source file; returns (dir, head).
    fn git_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .expect("git must be available for dirty-set tests");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "--quiet"]);
        run(&["config", "user.email", "hilo-test@example.invalid"]);
        run(&["config", "user.name", "Hilo Test"]);
        std::fs::write(dir.path().join("lib.rs"), "fn seed() {}\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not graph input\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "seed"]);
        let head = run(&["rev-parse", "HEAD"]);
        (dir, head)
    }

    fn dirty(dir: &Path) -> GitDirtySet {
        git_dirty_set(dir).expect("fixture must be a git repository")
    }

    #[test]
    fn clean_repo_reports_empty_set() {
        let (dir, _head) = git_repo();
        assert!(dirty(dir.path()).is_empty());
    }

    #[test]
    fn touch_only_change_is_not_dirty() {
        // RED-proof arm: an mtime-only change must NOT classify as dirty —
        // this is exactly the false dirty the (mtime, size) cache check
        // produces and the git-native set eliminates.
        let (dir, _head) = git_repo();
        let file = dir.path().join("lib.rs");
        let before = std::fs::read(&file).unwrap();
        let mtime_before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        // touch: rewrite IDENTICAL bytes so only the mtime moves.
        std::fs::write(&file, &before).unwrap();
        assert!(
            std::fs::metadata(&file).unwrap().modified().unwrap() > mtime_before,
            "fixture premise: the touch must move the mtime"
        );
        let d = dirty(dir.path());
        assert!(d.is_empty(), "touch-only must not be dirty: {d:?}");
    }

    #[test]
    fn content_edit_is_modified() {
        let (dir, _head) = git_repo();
        std::fs::write(dir.path().join("lib.rs"), "fn changed() {}\n").unwrap();
        let d = dirty(dir.path());
        assert_eq!(d.modified, BTreeSet::from(["lib.rs".to_string()]));
        assert!(!d.list_changed(), "a modify alone must not change the list");
    }

    #[test]
    fn untracked_file_is_added_not_modified() {
        let (dir, _head) = git_repo();
        std::fs::write(dir.path().join("new.py"), "import os\n").unwrap();
        let d = dirty(dir.path());
        assert_eq!(d.added, BTreeSet::from(["new.py".to_string()]));
        assert!(d.modified.is_empty());
        assert!(d.list_changed());
    }

    #[test]
    fn deleted_file_is_deleted() {
        let (dir, _head) = git_repo();
        std::fs::remove_file(dir.path().join("lib.rs")).unwrap();
        let d = dirty(dir.path());
        assert_eq!(d.deleted, BTreeSet::from(["lib.rs".to_string()]));
        assert!(d.list_changed());
    }

    #[test]
    fn staged_delete_is_deleted() {
        let (dir, _head) = git_repo();
        std::fs::remove_file(dir.path().join("lib.rs")).unwrap();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "-A"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let d = dirty(dir.path());
        assert_eq!(d.deleted, BTreeSet::from(["lib.rs".to_string()]));
    }

    #[test]
    fn staged_add_is_added() {
        let (dir, _head) = git_repo();
        std::fs::write(dir.path().join("mod.go"), "package main\n").unwrap();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "mod.go"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let d = dirty(dir.path());
        assert_eq!(d.added, BTreeSet::from(["mod.go".to_string()]));
    }

    #[test]
    fn rename_is_delete_plus_add() {
        let (dir, _head) = git_repo();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["mv", "lib.rs", "renamed.rs"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let d = dirty(dir.path());
        assert!(
            d.deleted.contains("lib.rs"),
            "rename must retire the old path: {d:?}"
        );
        assert!(
            d.added.contains("renamed.rs"),
            "rename must admit the new path: {d:?}"
        );
        assert!(d.list_changed());
    }

    #[test]
    fn non_source_files_are_ignored() {
        let (dir, _head) = git_repo();
        std::fs::write(dir.path().join("notes.txt"), "edited\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "# edited\n").unwrap();
        let d = dirty(dir.path());
        assert!(
            d.is_empty(),
            "non-source edits must not dirty the graph: {d:?}"
        );
    }

    #[test]
    fn paths_are_rebased_onto_subdirectory_root() {
        let (dir, _head) = git_repo();
        let sub = dir.path().join("crates").join("inner");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("lib.rs"), "fn seed() {}\n").unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "subdir seed"]);
        // Warm rooted at the subdirectory: the status path
        // `crates/inner/lib.rs` must be rebased to `lib.rs`.
        let d = git_dirty_set(&sub).expect("subdir of a repo is still a repo");
        assert!(d.is_empty(), "committed tree is clean: {d:?}");
        std::fs::write(sub.join("lib.rs"), "fn changed() {}\n").unwrap();
        let d = git_dirty_set(&sub).expect("subdir of a repo is still a repo");
        assert_eq!(d.modified, BTreeSet::from(["lib.rs".to_string()]));
        // A change OUTSIDE the warm root must not leak in.
        std::fs::write(dir.path().join("lib.rs"), "fn other() {}\n").unwrap();
        let d = git_dirty_set(&sub).unwrap();
        assert_eq!(d.modified, BTreeSet::from(["lib.rs".to_string()]));
    }

    #[test]
    fn commit_dirty_set_lists_changed_files() {
        let (dir, head1) = git_repo();
        std::fs::write(dir.path().join("lib.rs"), "fn changed() {}\n").unwrap();
        std::fs::write(dir.path().join("new.py"), "import os\n").unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["add", "-A"]);
        run(&["commit", "--quiet", "-m", "second"]);
        let head2 = run(&["rev-parse", "HEAD"]);

        // Worktree status is CLEAN (everything is committed) — this is
        // exactly the state `git status` cannot help with.
        assert!(dirty(dir.path()).is_empty());
        let d = git_commit_dirty_set(dir.path(), &head1, &head2)
            .expect("commit diff must resolve in a live repo");
        assert_eq!(d.modified, BTreeSet::from(["lib.rs".to_string()]));
        assert_eq!(d.added, BTreeSet::from(["new.py".to_string()]));
        assert!(d.list_changed(), "an added file changes the file list");

        // The built-at commit compared against itself is empty.
        let d = git_commit_dirty_set(dir.path(), &head2, &head2).unwrap();
        assert!(d.is_empty());
    }

    #[test]
    fn commit_dirty_set_marks_deleted_files() {
        let (dir, head1) = git_repo();
        std::fs::remove_file(dir.path().join("lib.rs")).unwrap();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["add", "-A"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["commit", "--quiet", "-m", "drop lib"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let head2 = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let d = git_commit_dirty_set(
            dir.path(),
            &head1,
            String::from_utf8_lossy(&head2.stdout).trim(),
        )
        .unwrap();
        assert_eq!(d.deleted, BTreeSet::from(["lib.rs".to_string()]));
    }

    #[test]
    fn commit_dirty_set_none_for_unknown_range() {
        let (dir, _head) = git_repo();
        assert_eq!(
            git_commit_dirty_set(dir.path(), "0".repeat(40).as_str(), "HEAD"),
            None,
            "an unreadable built-at sha must fail open to the hash fallback"
        );
    }

    #[test]
    fn quoted_paths_are_unescaped() {
        // git quotes paths containing special characters; classification
        // must survive the surrounding quotes (same trimming the freshness
        // check has always applied).
        let line = " M \"src/sp ace.rs\"";
        let mut d = GitDirtySet::default();
        classify_status_line(line, "", &mut d);
        assert_eq!(d.modified, BTreeSet::from(["src/sp ace.rs".to_string()]));
    }

    #[test]
    fn short_lines_and_ignored_are_skipped() {
        let mut d = GitDirtySet::default();
        classify_status_line("?? ", "", &mut d);
        assert!(d.is_empty());
        classify_status_line("!! vendor/lib.rs", "", &mut d);
        assert!(d.is_empty());
    }

    #[test]
    fn none_outside_repo() {
        let dir = outside_repo_tempdir();
        assert_eq!(git_dirty_set(dir.path()), None);
    }

    #[test]
    fn is_source_relevant_matches_language_table() {
        assert!(is_source_relevant("src/lib.rs"));
        assert!(is_source_relevant("a/b/main.py"));
        assert!(!is_source_relevant("notes.txt"));
        assert!(!is_source_relevant("README.md"));
        assert!(!is_source_relevant("Makefile"));
    }
}
