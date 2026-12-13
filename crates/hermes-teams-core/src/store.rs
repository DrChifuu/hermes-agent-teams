use crate::error::{Result, TeamsError};
use crate::types::{now_ms, TeamMessage, TeamPhase, TeamState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// Per-inbox counters memoized by `(len, mtime)`. `/state` and `status` poll every 1-2 s
/// over an inbox that rarely changes; rescanning 600 KB each tick kept `status` above its
/// 1 ms core target (B3/t18). Any append/rewrite changes length or mtime and invalidates.
#[derive(Clone)]
struct InboxCounts {
    len: u64,
    modified: Option<SystemTime>,
    lines: usize,
    unread: BTreeMap<String, usize>,
}

fn inbox_cache() -> &'static Mutex<HashMap<PathBuf, InboxCounts>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, InboxCounts>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
pub(crate) mod fault {
    #[derive(Clone, Copy, PartialEq)]
    pub enum Fault {
        OpenDir,
        SyncDir,
    }
    thread_local! { static ARMED: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) }; }
    pub fn arm(step: Fault) {
        ARMED.set(Some(step));
    }
    pub(super) fn check(step: Fault) -> std::io::Result<()> {
        if ARMED.get() == Some(step) {
            ARMED.set(None);
            return Err(std::io::Error::other("injected directory durability error"));
        }
        Ok(())
    }
}

/// fsync a directory so a completed rename is actually durable (t50).
///
/// Opening the directory can fail (`EACCES`, `EIO`) and so can `sync_all`; both are returned
/// to the caller. Reporting success after a rename that never reached the directory is a false
/// success: a power loss can bring back the old inode.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    fault::check(fault::Fault::OpenDir)?;
    let handle = File::open(dir)?;
    #[cfg(test)]
    fault::check(fault::Fault::SyncDir)?;
    handle.sync_all()?;
    Ok(())
}

/// Default state directory name inside each workspace.
pub const DEFAULT_STATE_DIR: &str = ".agent-teams";

/// Durable archive index kept at `<state_root>/archive-index.json` (t24/B2+B3).
pub const ARCHIVE_INDEX_FILE: &str = "archive-index.json";

/// Per-archived-team summary written next to its `team.json` (t21/B3).
pub const ARCHIVE_META_FILE: &str = "archive-meta.json";

const ARCHIVE_INDEX_VERSION: u32 = 1;

/// One archived team reduced to what an archive list needs.
///
/// Task outputs and inboxes stay in the archive; both the panel's `GET /api/v1/state
/// ?include_archived=1` and the session counter read this summary, so 33 archives cost one
/// small file instead of 3 MB of `team.json` (A §8: ≤100 KB / ≤5 ms). Full detail is still
/// available on demand through `GET /api/v1/team?archived=1` (t24/B3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveSummary {
    pub team_id: String,
    pub name: String,
    pub captain_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain_host: Option<String>,
    pub phase: TeamPhase,
    pub created_at: u64,
    pub updated_at: u64,
    pub task_count: usize,
    pub completed_count: usize,
    pub member_count: usize,
    #[serde(default)]
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<u64>,
    #[serde(default)]
    pub halted: bool,
    #[serde(default)]
    pub escalated: bool,
    #[serde(default)]
    pub archived_at: u64,
}

impl ArchiveSummary {
    #[must_use]
    pub fn from_team(team: &TeamState, archived_at: u64, message_count: usize) -> Self {
        Self {
            team_id: team.id.clone(),
            name: team.name.clone(),
            captain_session_id: team.captain_session_id.clone(),
            description: team.description.clone(),
            captain_provider: team.captain_provider.clone(),
            captain_model: team.captain_model.clone(),
            captain_host: team.captain_host.clone(),
            phase: team.effective_phase(),
            created_at: team.created_at,
            updated_at: team.updated_at.unwrap_or_else(|| {
                team.tasks
                    .iter()
                    .map(|t| t.updated_at)
                    .max()
                    .unwrap_or(team.created_at)
            }),
            task_count: team.tasks.len(),
            completed_count: team
                .tasks
                .iter()
                .filter(|t| t.status == crate::types::TaskStatus::Completed)
                .count(),
            member_count: team
                .members
                .iter()
                .filter(|m| m.status != crate::types::MemberStatus::Removed)
                .count(),
            message_count,
            resolution: team.resolution.clone(),
            approved_at: team.approved_at,
            halted: team.is_halted(),
            escalated: team.escalated.unwrap_or(false),
            archived_at,
        }
    }
}

/// Durable archive index: one small JSON file for the whole workspace archive.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveIndex {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub teams: Vec<ArchiveSummary>,
}

/// Exclusive advisory lock over a store root, held for the lifetime of the daemon.
///
/// `flock(2)` is released automatically when the process dies (including `kill -9`), so a
/// crash never strands the store behind a stale lock file (t18/B2, CONTRATO §7).
#[derive(Debug)]
pub struct StoreLock {
    _file: File,
    path: PathBuf,
}

impl StoreLock {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take the per-store single-writer lock. A second process gets `InvalidInput` instead of
/// mutating the same workspace over another port.
pub fn lock_store_root(root: &Path) -> Result<StoreLock> {
    fs::create_dir_all(root)?;
    let path = root.join(".hermes-teamsd.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)?;
    // `File::try_lock` (Rust 1.89+) is the safe wrapper over `flock(2)`; the workspace
    // forbids `unsafe`, and the lock is released automatically on drop/process death.
    if let Err(err) = file.try_lock() {
        if let std::fs::TryLockError::Error(io) = err {
            return Err(io.into());
        }
        return Err(TeamsError::InvalidInput(format!(
            "state store '{}' is already owned by another daemon ({}); refusing to write it",
            root.display(),
            path.display()
        )));
    }
    let mut owner = &file;
    let _ = owner.set_len(0);
    let _ = writeln!(owner, "{}", std::process::id());
    Ok(StoreLock { _file: file, path })
}

/// Disk-backed atomic persistence for teams, mailboxes, and archives.
#[derive(Debug, Clone)]
pub struct TeamStore {
    root: PathBuf,
}

/// Restore the per-task run mirror from the durable `runs` registry.
///
/// `Task::run_id` is deliberately not serialized (RT-08), so *every* read path that can
/// authorize or cancel an execution must hydrate it: `load_team` and the bulk scan used by
/// `/recover` alike. Skipping it in the scan made `handoff_cancellations()` compare a proof
/// with `run_id: Some(..)` against a task with `run_id: None`, so a handoff whose cancel
/// failed to enqueue was silently dropped (t46/HANDOFF-PREVIOUS-SID).
fn hydrate_run_ids(team: &mut TeamState) {
    for task in &mut team.tasks {
        task.run_id = team.runs.get(&task.id).cloned();
    }
}

impl TeamStore {
    /// Open or initialize a store at `<workspace>/<state_dir>`.
    pub fn for_workspace(workspace: impl AsRef<Path>, state_dir: Option<&str>) -> Self {
        let dir_name = state_dir.unwrap_or(DEFAULT_STATE_DIR);
        Self {
            root: workspace.as_ref().join(dir_name),
        }
    }

    /// Open a store directly at an explicit state root path.
    pub fn at_root(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Workspace that owns this store (`<workspace>/<state_dir>` -> `<workspace>`) so
    /// path-scope validation can resolve links against the real tree (t21/SCOPES).
    pub fn workspace_root(&self) -> Option<&Path> {
        self.root.parent()
    }

    pub fn team_dir(&self, team_id: &str) -> PathBuf {
        self.root.join(team_id)
    }

    pub fn archive_root(&self) -> PathBuf {
        self.root.join("archive")
    }

    pub fn archive_dir(&self, team_id: &str) -> PathBuf {
        self.archive_root().join(team_id)
    }

    pub fn team_file(&self, team_id: &str) -> PathBuf {
        self.team_dir(team_id).join("team.json")
    }

    pub fn inbox_dir(&self, team_id: &str) -> PathBuf {
        self.team_dir(team_id).join("inbox")
    }

    pub fn inbox_file(&self, team_id: &str, agent: &str) -> PathBuf {
        self.inbox_dir(team_id).join(format!("{agent}.jsonl"))
    }

    /// Persist `TeamState` atomically (write temp file -> sync -> rename).
    pub fn save_team(&self, team: &TeamState) -> Result<()> {
        validate_safe_id(&team.id)?;
        let dir = self.team_dir(&team.id);
        fs::create_dir_all(dir.join("inbox"))?;
        let target = dir.join("team.json");
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".team.json.{}.{}.{}.tmp",
            std::process::id(),
            now_ms(),
            seq
        ));
        let mut to_save = team.clone();
        to_save.updated_at = Some(now_ms());
        let bytes = serde_json::to_vec_pretty(&to_save)?;
        let written = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &target)?;
            // t50: a renamed file is only durable after the directory is synced. The failure is
            // propagated, never swallowed, so no caller can report a save that a crash may lose.
            sync_dir(&dir)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written?;
        Ok(())
    }

    /// Load an active team from disk.
    pub fn load_team(&self, team_id: &str) -> Result<TeamState> {
        validate_safe_id(team_id)?;
        let path = self.team_file(team_id);
        if !path.try_exists()? {
            return Err(TeamsError::TeamNotFound(team_id.to_string()));
        }
        let raw = fs::read(&path)?;
        let mut team: TeamState = serde_json::from_slice(&raw)?;
        hydrate_run_ids(&mut team);
        Ok(team)
    }

    /// Load an archived team by id (read-only; detail on demand, t24/B3).
    ///
    /// Archive folders may carry a `-<ts>` suffix when an id was reused, so the direct folder
    /// is tried first and then the archive is scanned by `team.id`.
    pub fn load_archived_team(&self, team_id: &str) -> Result<TeamState> {
        validate_safe_id(team_id)?;
        let direct = self.archive_dir(team_id).join("team.json");
        let path = if direct.is_file() {
            direct
        } else {
            let mut found = None;
            for dir in self.archive_dirs() {
                if let Ok(raw) = fs::read(dir.join("team.json")) {
                    if let Ok(team) = serde_json::from_slice::<TeamState>(&raw) {
                        if team.id == team_id {
                            found = Some(dir.join("team.json"));
                            break;
                        }
                    }
                }
            }
            found.ok_or_else(|| TeamsError::TeamNotFound(team_id.to_string()))?
        };
        let raw = fs::read(&path)?;
        let mut team: TeamState = serde_json::from_slice(&raw)?;
        for task in &mut team.tasks {
            task.run_id = team.runs.get(&task.id).cloned();
        }
        Ok(team)
    }

    /// List all active teams under the state root.
    pub fn list_active_teams(&self) -> Result<Vec<TeamState>> {
        Self::scan_teams_in(&self.root, true)
    }

    /// List all archived teams under `<state_root>/archive/`.
    pub fn list_archived_teams(&self) -> Result<Vec<TeamState>> {
        Self::scan_teams_in(&self.archive_root(), false)
    }

    /// Cheap per-session count of archived teams (t21/B3, pure since t24/B2).
    ///
    /// Reads only the durable archive index (or the per-team `archive-meta.json` fallback) and
    /// **never writes**: a `GET /api/v1/state` must not mutate the store, so the legacy
    /// backfill moved to [`Self::rebuild_archive_index`], which runs inside the write engine.
    pub fn count_archived_teams_for_session(&self, session_id: &str) -> usize {
        let sid = session_id.trim();
        if sid.is_empty() {
            return self.count_archived_teams();
        }
        if let Some(index) = self.read_archive_index() {
            return index
                .teams
                .iter()
                .filter(|t| t.captain_session_id == sid)
                .count();
        }
        let dir = self.archive_root();
        let Ok(entries) = fs::read_dir(&dir) else {
            return 0;
        };
        let mut count = 0usize;
        for entry in entries.flatten() {
            let team_dir = entry.path();
            let meta_path = team_dir.join(ARCHIVE_META_FILE);
            if let Ok(raw) = fs::read(&meta_path) {
                if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&raw) {
                    if meta
                        .get("captainSessionId")
                        .and_then(serde_json::Value::as_str)
                        == Some(sid)
                    {
                        count += 1;
                    }
                    continue;
                }
            }
            // Legacy archive without meta: read-only parse, no backfill on the read path.
            let Ok(raw) = fs::read(team_dir.join("team.json")) else {
                continue;
            };
            if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&raw) {
                if meta
                    .get("captainSessionId")
                    .and_then(serde_json::Value::as_str)
                    == Some(sid)
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Fast count of archived teams without reading/parsing `team.json` or inbox files.
    pub fn count_archived_teams(&self) -> usize {
        if let Some(index) = self.read_archive_index() {
            return index.teams.len();
        }
        let dir = self.archive_root();
        let Ok(entries) = fs::read_dir(&dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| e.path().join("team.json").is_file())
            .count()
    }

    pub fn archive_index_path(&self) -> PathBuf {
        self.root.join(ARCHIVE_INDEX_FILE)
    }

    /// Read the durable archive index. Pure: no directory scan, no writes.
    ///
    /// The index is only trusted when its size matches the number of archive folders that
    /// still hold a `team.json`; an out-of-band copy/delete invalidates it and the caller
    /// falls back to per-team metadata until the next rebuild (write path).
    pub fn read_archive_index(&self) -> Option<ArchiveIndex> {
        let raw = fs::read(self.archive_index_path()).ok()?;
        let index: ArchiveIndex = serde_json::from_slice(&raw).ok()?;
        if index.version != ARCHIVE_INDEX_VERSION {
            return None;
        }
        (index.teams.len() == self.archive_dirs().len()).then_some(index)
    }

    /// Summaries of archived teams, optionally scoped to one captain session (pure read).
    pub fn archive_summaries(&self, session_id: Option<&str>) -> Option<Vec<ArchiveSummary>> {
        let index = self.read_archive_index()?;
        let sid = session_id.map(str::trim).filter(|s| !s.is_empty());
        Some(
            index
                .teams
                .into_iter()
                .filter(|t| sid.is_none_or(|sid| t.captain_session_id == sid))
                .collect(),
        )
    }

    fn archive_dirs(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.archive_root()) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("team.json").is_file())
            .collect()
    }

    fn write_archive_index(&self, index: &ArchiveIndex) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        let target = self.archive_index_path();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.root.join(format!(
            ".archive-index.{}.{}.{}.tmp",
            std::process::id(),
            now_ms(),
            seq
        ));
        let bytes = serde_json::to_vec(index)?;
        let written = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &target)?;
            sync_dir(&self.root)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written?;
        Ok(())
    }

    /// Rebuild the archive index and backfill legacy `archive-meta.json` files.
    ///
    /// This is a **write** operation: callers must hold the store write engine (daemon
    /// startup, archive/purge). A panel poll never calls it (t24/B2).
    pub fn rebuild_archive_index(&self) -> Result<ArchiveIndex> {
        let mut teams = Vec::new();
        for dir in self.archive_dirs() {
            let raw = fs::read(dir.join("team.json"))?;
            let Ok(team) = serde_json::from_slice::<TeamState>(&raw) else {
                continue;
            };
            let archived_at = fs::metadata(dir.join("team.json"))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or_else(now_ms, |d| d.as_millis() as u64);
            let summary =
                ArchiveSummary::from_team(&team, archived_at, self.count_team_messages(&dir));
            if let Ok(bytes) = serde_json::to_vec(&summary) {
                let _ = fs::write(dir.join(ARCHIVE_META_FILE), bytes);
            }
            teams.push(summary);
        }
        teams.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        let index = ArchiveIndex {
            version: ARCHIVE_INDEX_VERSION,
            teams,
        };
        self.write_archive_index(&index)?;
        Ok(index)
    }

    /// Insert/replace one entry in the durable index after an archive operation.
    pub fn upsert_archive_summary(&self, summary: ArchiveSummary) {
        let Some(mut index) = self.read_archive_index() else {
            // No index, or an index that no longer matches the archive folders (legacy
            // archives from before t24, or an out-of-band copy/delete). Starting a fresh
            // one-entry index here would be *invalid* by `read_archive_index`'s own size
            // check, so every later GET falls back to full snapshots (4.3 MB / 260 ms with
            // 37 archives, measured in t26). Rebuild once from disk on this write path.
            let _ = self.rebuild_archive_index();
            return;
        };
        index.teams.retain(|t| t.team_id != summary.team_id);
        index.teams.push(summary);
        index.teams.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        let _ = self.write_archive_index(&index);
    }

    fn scan_teams_in(dir: &Path, skip_archive: bool) -> Result<Vec<TeamState>> {
        if !dir.try_exists()? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if skip_archive && name == "archive" {
                continue;
            }
            let path = entry.path().join("team.json");
            if entry.file_type()?.is_dir() && path.try_exists()? {
                // t50/RECOVER-FALSE-SUCCESS: a team that cannot be read must fail the scan.
                // Silently skipping it let `/recover` answer `ok:true, recovered:0` while a
                // live team (and its queued effects) stayed stranded forever. `NotFound` is
                // the one benign race: the team was archived or deleted between `is_file`
                // and `read`.
                let raw = match fs::read(&path) {
                    Ok(raw) => raw,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(TeamsError::Io(std::io::Error::new(
                            err.kind(),
                            format!("cannot read {}: {err}", path.display()),
                        )))
                    }
                };
                match serde_json::from_slice::<TeamState>(&raw) {
                    Ok(mut team) => {
                        // t46/HANDOFF-PREVIOUS-SID recovery: the scan feeds `/recover`,
                        // which must see the same execution identity as `load_team`.
                        // Without this hydration `task.run_id` stayed `None`, so
                        // `handoff_cancellations()` matched no proof and recovery
                        // answered `ok:true` while dropping the handoff cancel.
                        hydrate_run_ids(&mut team);
                        out.push(team);
                    }
                    Err(err) => {
                        // A corrupt `team.json` is not an empty workspace either: report it
                        // so the caller retries instead of declaring recovery complete.
                        return Err(TeamsError::InvalidInput(format!(
                            "state store is unreadable: {} is not a team: {err}",
                            path.display()
                        )));
                    }
                }
            }
        }
        out.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        Ok(out)
    }

    /// Find the active team currently led by `captain_session_id`.
    pub fn find_by_captain(&self, captain_session_id: &str) -> Result<Option<TeamState>> {
        let teams = self.list_active_teams()?;
        Ok(teams
            .into_iter()
            .find(|t| t.captain_session_id == captain_session_id))
    }

    /// Move an active team directory into `<state_root>/archive/<teamId>/` (retaining full history).
    pub fn archive_team(&self, team: &TeamState) -> Result<PathBuf> {
        self.save_team(team)?;
        fs::create_dir_all(self.archive_root())?;
        let src = self.team_dir(&team.id);
        let mut dst = self.archive_dir(&team.id);
        if dst.exists() {
            dst = self
                .archive_root()
                .join(format!("{}-{}", team.id, now_ms()));
        }
        fs::rename(&src, &dst)?;
        // Summary + durable index so neither the archive list nor the session counter has to
        // parse the archived `team.json` again (t21/B3 / t24/B3).
        let summary = ArchiveSummary::from_team(team, now_ms(), self.count_team_messages(&dst));
        if let Ok(bytes) = serde_json::to_vec(&summary) {
            let _ = fs::write(dst.join(ARCHIVE_META_FILE), bytes);
        }
        self.upsert_archive_summary(summary);
        Ok(dst)
    }

    /// Permanently remove an active team directory (`<state_root>/<teamId>/`).
    pub fn delete_active_team(&self, team_id: &str) -> Result<()> {
        validate_safe_id(team_id)?;
        let dir = self.team_dir(team_id);
        if !dir.is_dir() {
            return Err(TeamsError::TeamNotFound(team_id.to_string()));
        }
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Permanently remove an archived team directory under `<state_root>/archive/`.
    /// Matches either the direct folder `<teamId>` or any archive folder whose `team.json` has `id == teamId`.
    pub fn delete_archived_team(&self, team_id: &str) -> Result<()> {
        validate_safe_id(team_id)?;
        let direct = self.archive_dir(team_id);
        if direct.is_dir() {
            fs::remove_dir_all(&direct)?;
            let _ = self.rebuild_archive_index();
            return Ok(());
        }
        let arch_root = self.archive_root();
        if arch_root.is_dir() {
            for entry in fs::read_dir(&arch_root)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let tf = path.join("team.json");
                if tf.is_file() {
                    if let Ok(raw) = fs::read(&tf) {
                        if let Ok(team) = serde_json::from_slice::<TeamState>(&raw) {
                            if team.id == team_id {
                                fs::remove_dir_all(&path)?;
                                let _ = self.rebuild_archive_index();
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
        Err(TeamsError::TeamNotFound(team_id.to_string()))
    }

    /// Check whether an archived team with `team_id` exists in this store.
    pub fn has_archived_team(&self, team_id: &str) -> bool {
        if self.archive_dir(team_id).join("team.json").is_file() {
            return true;
        }
        let arch_root = self.archive_root();
        let Ok(entries) = fs::read_dir(&arch_root) else {
            return false;
        };
        for entry in entries.flatten() {
            let tf = entry.path().join("team.json");
            if let Ok(raw) = fs::read(&tf) {
                if let Ok(team) = serde_json::from_slice::<TeamState>(&raw) {
                    if team.id == team_id {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Append one message to `<team>/inbox/<to>.jsonl`.
    pub fn append_message(&self, team_id: &str, msg: &TeamMessage) -> Result<()> {
        validate_safe_id(team_id)?;
        validate_safe_id(&msg.to)?;
        let inbox = self.inbox_dir(team_id);
        fs::create_dir_all(&inbox)?;
        let path = self.inbox_file(team_id, &msg.to);
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    /// Read all messages in `<team>/inbox/<agent>.jsonl`.
    pub fn read_inbox(&self, team_id: &str, agent: &str) -> Result<Vec<TeamMessage>> {
        validate_safe_id(team_id)?;
        validate_safe_id(agent)?;
        let path = self.inbox_file(team_id, agent);
        read_jsonl(&path)
    }

    /// Rewrite `<team>/inbox/<agent>.jsonl` atomically (used for marking delivered/read/discarded).
    pub fn write_inbox(&self, team_id: &str, agent: &str, messages: &[TeamMessage]) -> Result<()> {
        validate_safe_id(team_id)?;
        validate_safe_id(agent)?;
        let inbox = self.inbox_dir(team_id);
        fs::create_dir_all(&inbox)?;
        let target = self.inbox_file(team_id, agent);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = inbox.join(format!(
            ".{agent}.jsonl.{}.{}.{}.tmp",
            std::process::id(),
            now_ms(),
            seq
        ));
        let to_write = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp)?;
            for msg in messages {
                let mut line = serde_json::to_string(msg).map_err(std::io::Error::other)?;
                line.push('\n');
                file.write_all(line.as_bytes())?;
            }
            file.sync_all()?;
            fs::rename(&tmp, &target)?;
            sync_dir(&inbox)
        })();
        if to_write.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        to_write?;
        Ok(())
    }

    /// Count all messages across all inbox files of a team (active or archived).
    pub fn count_team_messages(&self, team_dir: &Path) -> usize {
        let inbox = team_dir.join("inbox");
        let Ok(entries) = fs::read_dir(inbox) else {
            return 0;
        };
        let mut total = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                // Line counting only: mailbox totals must stay O(bytes), not O(parse) (A §7 F4).
                total += count_jsonl_lines(&path);
            }
        }
        total
    }

    /// Read all messages across all inbox files of a team (active or archived), sorted newest-first.
    pub fn read_all_team_messages(&self, team_dir: &Path) -> Vec<TeamMessage> {
        let inbox = team_dir.join("inbox");
        let Ok(entries) = fs::read_dir(inbox) else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Ok(msgs) = read_jsonl(&path) {
                    all.extend(msgs);
                }
            }
        }
        all.sort_by_key(|m| std::cmp::Reverse(m.ts));
        all
    }

    /// One read per inbox file: total messages + unread per agent (status hot path).
    pub fn inbox_stats(&self, team_dir: &Path) -> (usize, BTreeMap<String, usize>) {
        let inbox = team_dir.join("inbox");
        let mut total = 0usize;
        let mut unread = BTreeMap::new();
        let Ok(entries) = fs::read_dir(&inbox) else {
            return (0, unread);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let agent = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let meta = fs::metadata(&path).ok();
            let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
            let modified = meta.as_ref().and_then(|m| m.modified().ok());
            let cached = inbox_cache().lock().ok().and_then(|cache| {
                cache
                    .get(&path)
                    .filter(|c| c.len == len && c.modified == modified)
                    .cloned()
            });
            let counts = if let Some(hit) = cached {
                hit
            } else {
                let Ok(data) = fs::read(&path) else {
                    continue;
                };
                let mut lines = 0usize;
                let mut unread_lines = 0usize;
                for line in data.split(|b| *b == b'\n') {
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    lines += 1;
                    if line_is_unread(line) {
                        unread_lines += 1;
                    }
                }
                let mut unread_map = BTreeMap::new();
                unread_map.insert(agent.clone(), unread_lines);
                let fresh = InboxCounts {
                    len,
                    modified,
                    lines,
                    unread: unread_map,
                };
                if let Ok(mut cache) = inbox_cache().lock() {
                    if cache.len() > 256 {
                        cache.clear();
                    }
                    cache.insert(path.clone(), fresh.clone());
                }
                fresh
            };
            total += counts.lines;
            let value = counts.unread.get(&agent).copied().unwrap_or(0);
            unread.insert(agent, value);
        }
        (total, unread)
    }

    /// Count unread (undiscarded & unread) messages for one member.
    ///
    /// Fast path: a message is unread iff its JSONL line carries neither `"readAt"` nor
    /// `"discardedAt"` (both are `skip_serializing_if = "Option::is_none"`). Scanning bytes
    /// avoids allocating/parsing thousands of messages on every `/state` and `status`
    /// (B3/t18). Escaped quotes inside `content` cannot spoof the keys because they are
    /// serialized as `\"readAt\":`, not `"readAt":`.
    pub fn count_unread(&self, team_dir: &Path, agent: &str) -> usize {
        let path = team_dir.join("inbox").join(format!("{agent}.jsonl"));
        let Ok(data) = fs::read(&path) else {
            return 0;
        };
        data.split(|b| *b == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
            .filter(|line| line_is_unread(line))
            .count()
    }
}

/// A line is unread iff it has no `"readAt"`/`"discardedAt"` key.
///
/// Both keys serialize after `"ts"`, so only the tail is scanned: the body (which may be
/// large) never reaches the hot loop. Escaped quotes in `content` break the raw pattern and
/// cannot spoof a key.
fn line_is_unread(line: &[u8]) -> bool {
    let from = find_json_key(line, b"ts").unwrap_or(0);
    let tail = &line[from..];
    !line_has_json_key(tail, b"readAt") && !line_has_json_key(tail, b"discardedAt")
}

/// Index of the opening quote of `"key":`, or `None`.
fn find_json_key(line: &[u8], key: &[u8]) -> Option<usize> {
    if line.len() < key.len() + 4 {
        return None;
    }
    let last = line.len() - key.len() - 4;
    for i in 0..=last {
        if line[i] == b'"'
            && &line[i + 1..i + 1 + key.len()] == key
            && line[i + 1 + key.len()] == b'"'
            && line[i + 2 + key.len()] == b':'
        {
            return Some(i);
        }
    }
    None
}

/// Single-pass `"key":` detector over a JSONL line (see `count_unread`).
fn line_has_json_key(line: &[u8], key: &[u8]) -> bool {
    if line.len() < key.len() + 4 {
        return false;
    }
    let last = line.len() - key.len() - 4;
    for i in 0..=last {
        if line[i] != b'"' {
            continue;
        }
        let name = &line[i + 1..i + 1 + key.len()];
        if name == key && line[i + 1 + key.len()] == b'"' && line[i + 2 + key.len()] == b':' {
            return true;
        }
    }
    false
}

fn validate_safe_id(team_id: &str) -> Result<()> {
    let clean = team_id.trim();
    if clean.is_empty()
        || clean == "."
        || clean == ".."
        || clean.contains('/')
        || clean.contains('\\')
        || clean.contains('\0')
    {
        return Err(TeamsError::InvalidInput(format!(
            "invalid team id '{team_id}'"
        )));
    }
    Ok(())
}

fn count_jsonl_lines(path: &Path) -> usize {
    let Ok(file) = File::open(path) else {
        return 0;
    };
    BufReader::new(file)
        .lines()
        .map_while(|line| line.ok())
        .filter(|line| !line.trim().is_empty())
        .count()
}

fn read_jsonl(path: &Path) -> Result<Vec<TeamMessage>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<TeamMessage>(trimmed) {
            out.push(msg);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TeamMessage;

    fn msg(id: &str, content: &str) -> TeamMessage {
        TeamMessage {
            id: id.to_string(),
            from: "captain".to_string(),
            to: "m1".to_string(),
            content: content.to_string(),
            ts: 1_797_000_000_000,
            delivery_claimed_at: None,
            delivered_at: None,
            read_at: None,
            task_id: None,
            attempt_id: None,
            source_task_id: None,
            source_attempt_id: None,
            source_task_status: None,
            discarded_at: None,
        }
    }

    #[test]
    fn unread_fast_path_matches_parse_and_ignores_quoted_keys() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let store = TeamStore::for_workspace(dir.path(), None);
        store
            .append_message("t1", &msg("a", "hola"))
            .expect("append");
        let mut read = msg("b", "leido");
        read.read_at = Some(5);
        store.append_message("t1", &read).expect("append");
        let mut discarded = msg("c", "descartado");
        discarded.discarded_at = Some(6);
        store.append_message("t1", &discarded).expect("append");
        // Escaped quotes inside content serialize as \"readAt\": and must not spoof the key.
        store
            .append_message("t1", &msg("d", "texto \"readAt\": 123 dentro"))
            .expect("append");

        assert_eq!(store.count_unread(&store.team_dir("t1"), "m1"), 2);
        assert_eq!(store.count_team_messages(&store.team_dir("t1")), 4);

        // The memoized stats must invalidate when the inbox grows (polling correctness).
        let first = store.inbox_stats(&store.team_dir("t1"));
        let second = store.inbox_stats(&store.team_dir("t1"));
        assert_eq!(first, second, "sin cambios, el memo devuelve lo mismo");
        store
            .append_message("t1", &msg("e", "nuevo"))
            .expect("append");
        let (total, unread) = store.inbox_stats(&store.team_dir("t1"));
        assert_eq!(total, 5);
        assert_eq!(unread.get("m1").copied(), Some(3));
    }

    #[test]
    fn store_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let root = dir.path().join(".agent-teams");
        let first = lock_store_root(&root).expect("first lock");
        assert!(
            lock_store_root(&root).is_err(),
            "a second writer must be refused while the first holds the store"
        );
        drop(first);
        let second = lock_store_root(&root).expect("lock after drop");
        assert!(second.path().ends_with(".hermes-teamsd.lock"));
    }
}
