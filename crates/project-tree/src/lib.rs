use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use git2::{Repository, Sort, Status, StatusOptions};
use ignore::WalkBuilder;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;

const WATCHER_DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_SCAN_ENTRIES: usize = 15_000;
const MAX_RECENT_COMMITS: usize = 30;
const HEAVY_IGNORED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".pnpm-store",
    ".next",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".cache",
    ".cargo",
    ".rustup",
    ".local",
    ".npm",
    ".nvm",
    ".mozilla",
    ".config",
    ".var",
    "snap",
];

#[derive(Debug, Error)]
pub enum ProjectTreeError {
    #[error("Invalid root path: {0}")]
    InvalidPath(PathBuf),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Git error: {0}")]
    Git(#[from] git2::Error),
    #[error("Notify watcher error: {0}")]
    Notify(#[from] notify::Error),
    #[error("Ignore walk error: {0}")]
    Ignore(#[from] ignore::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitStatus {
    Clean,
    Modified,
    Added,
    Deleted,
    Untracked,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileChange {
    pub rel_path: String,
    pub status: GitStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommitSummary {
    pub short_id: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct GitInfo {
    pub is_repo: bool,
    pub branch: String,
    pub modified_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub recent_changes: Vec<GitFileChange>,
    pub recent_commits: Vec<GitCommitSummary>,
    pub status_by_path: HashMap<PathBuf, GitStatus>,
}

impl Default for GitInfo {
    fn default() -> Self {
        Self {
            is_repo: false,
            branch: String::from("no-git"),
            modified_files: Vec::new(),
            untracked_files: Vec::new(),
            recent_changes: Vec::new(),
            recent_commits: Vec::new(),
            status_by_path: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNode {
    pub name: String,
    pub path: PathBuf,
    pub rel_path: String,
    pub is_dir: bool,
    pub is_ignored: bool,
    pub git_status: GitStatus,
    pub children: Vec<FileNode>,
}

impl FileNode {
    pub fn new_root(path: PathBuf) -> Result<Self, ProjectTreeError> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| String::from("workspace"));

        Ok(Self {
            name,
            path,
            rel_path: String::new(),
            is_dir: true,
            is_ignored: false,
            git_status: GitStatus::Clean,
            children: Vec::new(),
        })
    }

    pub fn is_heavy_dir_name(name: &str) -> bool {
        name == ".git" || HEAVY_IGNORED_DIRS.contains(&name)
    }
}

pub fn read_git_info(root: &Path) -> GitInfo {
    let Ok(repo) = Repository::discover(root) else {
        return GitInfo::default();
    };

    let workdir = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf());

    let branch = match repo.head() {
        Ok(head) => {
            if head.is_branch() {
                head.shorthand().unwrap_or("HEAD").to_string()
            } else if let Some(oid) = head.target() {
                let hex = oid.to_string();
                let short = hex.get(..7).unwrap_or(&hex);
                format!("HEAD ({short})")
            } else {
                String::from("detached")
            }
        }
        // Unborn HEAD (fresh `git init` before first commit): read symbolic target from HEAD
        Err(_) => repo
            .find_reference("HEAD")
            .ok()
            .and_then(|reference| {
                reference
                    .symbolic_target()
                    .and_then(|target| target.strip_prefix("refs/heads/"))
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| String::from("main")),
    };

    let mut opts = StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);

    let mut modified_files = Vec::new();
    let mut untracked_files = Vec::new();
    let mut recent_changes = Vec::new();
    let mut status_by_path = HashMap::new();

    if let Ok(statuses) = repo.statuses(Some(&mut opts)) {
        for entry in statuses.iter() {
            let Some(rel_str) = entry.path() else {
                continue;
            };
            let st = entry.status();
            let mapped = classify_git_status(st);
            if mapped == GitStatus::Clean || mapped == GitStatus::Ignored {
                continue;
            }

            let abs_path = normalize_join(&workdir, rel_str);
            let display_rel = abs_path
                .strip_prefix(root)
                .ok()
                .map(path_to_slash_string)
                .unwrap_or_else(|| rel_str.replace('\\', "/"));

            match mapped {
                GitStatus::Untracked => untracked_files.push(display_rel.clone()),
                GitStatus::Modified | GitStatus::Added | GitStatus::Deleted => {
                    modified_files.push(display_rel.clone());
                }
                _ => {}
            }

            recent_changes.push(GitFileChange {
                rel_path: display_rel,
                status: mapped,
            });

            status_by_path.insert(abs_path.clone(), mapped);

            // Propagar indicador de cambio a las carpetas padre dentro de `root`
            let mut ancestor = abs_path.parent();
            while let Some(parent) = ancestor {
                if !parent.starts_with(root) || parent == root {
                    break;
                }
                status_by_path
                    .entry(parent.to_path_buf())
                    .or_insert(GitStatus::Modified);
                ancestor = parent.parent();
            }
        }
    }

    let recent_commits = read_recent_commits(&repo, MAX_RECENT_COMMITS);

    GitInfo {
        is_repo: true,
        branch,
        modified_files,
        untracked_files,
        recent_changes,
        recent_commits,
        status_by_path,
    }
}

fn read_recent_commits(repo: &Repository, limit: usize) -> Vec<GitCommitSummary> {
    let Ok(mut revwalk) = repo.revwalk() else {
        return Vec::new();
    };
    let _ = revwalk.set_sorting(Sort::TIME);
    if revwalk.push_head().is_err() {
        return Vec::new();
    }

    let mut commits = Vec::new();
    for oid_res in revwalk.take(limit) {
        let Ok(oid) = oid_res else {
            continue;
        };
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };
        let hex = oid.to_string();
        let short_id = hex.get(..7).unwrap_or(&hex).to_string();
        let summary = commit
            .summary()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(no message)")
            .to_string();
        commits.push(GitCommitSummary { short_id, summary });
    }
    commits
}

fn classify_git_status(st: Status) -> GitStatus {
    if st.intersects(Status::WT_NEW) {
        GitStatus::Untracked
    } else if st.intersects(Status::INDEX_NEW) {
        GitStatus::Added
    } else if st.intersects(Status::WT_DELETED | Status::INDEX_DELETED) {
        GitStatus::Deleted
    } else if st.intersects(
        Status::WT_MODIFIED
            | Status::INDEX_MODIFIED
            | Status::WT_RENAMED
            | Status::INDEX_RENAMED
            | Status::WT_TYPECHANGE
            | Status::INDEX_TYPECHANGE,
    ) {
        GitStatus::Modified
    } else if st.intersects(Status::IGNORED) {
        GitStatus::Ignored
    } else {
        GitStatus::Clean
    }
}

fn normalize_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in rel.split(['/', '\\']) {
        if !part.is_empty() {
            out.push(part);
        }
    }
    out
}

fn path_to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn scan_workspace(root: &Path) -> Result<Vec<FileNode>, ProjectTreeError> {
    let mut git_info = read_git_info(root);
    scan_workspace_with_git(root, &mut git_info)
}

pub fn scan_workspace_with_git(
    root: &Path,
    git_info: &mut GitInfo,
) -> Result<Vec<FileNode>, ProjectTreeError> {
    if !root.exists() {
        return Err(ProjectTreeError::InvalidPath(root.to_path_buf()));
    }

    // 1. Primera pasada rápida con reglas de `.gitignore` activas para conocer qué rutas NO están ignoradas.
    let mut non_ignored_set = HashSet::new();
    let max_walk_depth = if git_info.is_repo { 12 } else { 3 };
    let standard_walker = WalkBuilder::new(root)
        .max_depth(Some(max_walk_depth))
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(name) = entry.file_name().to_str() else {
                return true;
            };
            !FileNode::is_heavy_dir_name(name)
        })
        .build();

    for entry in standard_walker.flatten() {
        non_ignored_set.insert(entry.into_path());
        if non_ignored_set.len() >= MAX_SCAN_ENTRIES {
            break;
        }
    }

    // 2. Construcción recursiva usando `WalkBuilder` con `git_ignore(false)` por nivel,
    //    incluyendo archivos/carpetas ignorados con `is_ignored = true` y sin expandir el interior
    //    profundo de directorios pesados ignorados más allá de su primer nivel para mantener <60 MB RAM.
    let mut visited_count = 0usize;
    let nodes = scan_dir_level(
        root,
        root,
        false,
        0,
        &non_ignored_set,
        &git_info.status_by_path,
        &mut visited_count,
    );

    git_info.status_by_path.clear();
    git_info.status_by_path.shrink_to_fit();
    git_info.modified_files.shrink_to_fit();
    git_info.untracked_files.shrink_to_fit();
    git_info.recent_changes.shrink_to_fit();
    git_info.recent_commits.shrink_to_fit();

    Ok(nodes)
}

fn scan_dir_level(
    root: &Path,
    current_dir: &Path,
    parent_ignored: bool,
    depth: usize,
    non_ignored_set: &HashSet<PathBuf>,
    git_statuses: &HashMap<PathBuf, GitStatus>,
    visited_count: &mut usize,
) -> Vec<FileNode> {
    if *visited_count >= MAX_SCAN_ENTRIES || depth > 12 {
        return Vec::new();
    }

    let walker = WalkBuilder::new(current_dir)
        .max_depth(Some(1))
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .build();

    let mut nodes = Vec::new();

    for entry_res in walker {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path().to_path_buf();
        if path == current_dir {
            continue;
        }

        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }

        *visited_count += 1;
        if *visited_count > MAX_SCAN_ENTRIES {
            break;
        }

        let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        let is_ignored = parent_ignored || !non_ignored_set.contains(&path);

        let rel_path = path
            .strip_prefix(root)
            .ok()
            .map(path_to_slash_string)
            .unwrap_or_else(|| name.clone());

        let mut git_status = if is_ignored {
            GitStatus::Ignored
        } else {
            git_statuses
                .get(&path)
                .copied()
                .unwrap_or(GitStatus::Clean)
        };

        let should_skip_deep_children =
            is_dir && is_ignored && FileNode::is_heavy_dir_name(&name) && depth >= 1;

        let children = if is_dir && !should_skip_deep_children {
            let max_depth_for_branch = if is_ignored && FileNode::is_heavy_dir_name(&name) {
                // Para carpetas pesadas ignoradas en la raíz (ej. node_modules o target),
                // cargamos solo su primer nivel directo para que se puedan expandir sin saturar RAM.
                11
            } else {
                depth + 1
            };
            scan_dir_level(
                root,
                &path,
                is_ignored,
                max_depth_for_branch,
                non_ignored_set,
                git_statuses,
                visited_count,
            )
        } else {
            Vec::new()
        };

        if is_dir && !is_ignored && git_status == GitStatus::Clean {
            if children.iter().any(|c| {
                matches!(
                    c.git_status,
                    GitStatus::Modified | GitStatus::Added | GitStatus::Deleted | GitStatus::Untracked
                )
            }) {
                git_status = GitStatus::Modified;
            }
        }

        nodes.push(FileNode {
            name,
            path,
            rel_path,
            is_dir,
            is_ignored,
            git_status,
            children,
        });
    }

    sort_file_nodes(&mut nodes);
    nodes.shrink_to_fit();
    nodes
}

fn sort_file_nodes(nodes: &mut [FileNode]) {
    nodes.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a
            .name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.name.cmp(&b.name)),
    });
}

pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<()>,
}

impl WorkspaceWatcher {
    pub fn new(
        root: &Path,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, ProjectTreeError> {
        let (raw_tx, raw_rx) = mpsc::channel::<()>();
        let (debounced_tx, debounced_rx) = mpsc::channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let is_relevant = matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                );
                if !is_relevant {
                    return;
                }

                // Ignorar escrituras internas dentro de .git/objects o .git/logs que no sean refs/HEAD/index
                let only_internal_git_lock = !event.paths.is_empty()
                    && event.paths.iter().all(|p| {
                        let s = p.to_string_lossy();
                        s.ends_with(".lock")
                    });
                if !only_internal_git_lock {
                    let _ = raw_tx.send(());
                }
            }
        })?;

        // Registrar el directorio raíz en modo no recursivo y solo hacer watch recursivo
        // en subdirectorios de primer nivel que no sean pesados/ignorados.
        watcher.watch(root, RecursiveMode::NonRecursive)?;
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !FileNode::is_heavy_dir_name(&name_str) && !name_str.starts_with('.') {
                        let _ = watcher.watch(&path, RecursiveMode::Recursive);
                    }
                }
            }
        }

        // Watch `.git` HEAD/index (non-recursive) and `.git/refs` (recursive) so branch
        // checkouts and new commits refresh the sidebar without monitoring `.git/objects`.
        if let Ok(repo) = Repository::discover(root) {
            let git_dir = repo.path();
            let _ = watcher.watch(git_dir, RecursiveMode::NonRecursive);
            let refs_dir = git_dir.join("refs");
            if refs_dir.is_dir() {
                let _ = watcher.watch(&refs_dir, RecursiveMode::Recursive);
            }
        }

        thread::spawn(move || {
            while raw_rx.recv().is_ok() {
                // Ventana de debounce de ~200 ms: drenar ráfagas de eventos continuos
                loop {
                    match raw_rx.recv_timeout(WATCHER_DEBOUNCE) {
                        Ok(()) => continue,
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                let _ = debounced_tx.send(());
                if let Some(ref cb) = on_change {
                    cb();
                }
            }
        });

        Ok(Self {
            _watcher: watcher,
            rx: debounced_rx,
        })
    }

    pub fn try_recv_change(&self) -> bool {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::Signature;

    #[test]
    fn test_read_git_info_unborn_and_commits() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "sack_project_tree_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir)?;

        let repo = Repository::init(&temp_dir)?;
        repo.set_head("refs/heads/main")?;

        let unborn_info = read_git_info(&temp_dir);
        assert!(unborn_info.is_repo);
        assert_eq!(unborn_info.branch, "main");
        assert!(unborn_info.recent_commits.is_empty());

        std::fs::write(temp_dir.join("hello.txt"), "hello\n")?;
        let mut index = repo.index()?;
        index.add_path(Path::new("hello.txt"))?;
        index.write()?;
        let tree_oid = index.write_tree()?;
        let tree = repo.find_tree(tree_oid)?;
        let sig = Signature::now("Test User", "test@example.com")?;
        let first_oid = repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "feat: initial commit",
            &tree,
            &[],
        )?;
        let first_commit = repo.find_commit(first_oid)?;
        let second_oid = repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "fix: second commit",
            &tree,
            &[&first_commit],
        )?;

        let info = read_git_info(&temp_dir);
        assert!(info.is_repo);
        assert_eq!(info.branch, "main");
        assert_eq!(info.recent_commits.len(), 2);
        assert_eq!(info.recent_commits[0].summary, "fix: second commit");
        assert_eq!(
            info.recent_commits[0].short_id,
            second_oid.to_string()[..7]
        );
        assert_eq!(info.recent_commits[1].summary, "feat: initial commit");

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }
}
