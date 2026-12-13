//! Persisted lifecycle operation records for `start-instance`.
//!
//! The store backs two contracts: convergence (a second identical request must
//! converge on the already-owned instance instead of launching another host) and
//! the guarded stop operation (only the operation that launched a process may
//! stop it).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::application::atomic_file;
use crate::domain::start_instance::{
    LIFECYCLE_DIR_NAME, LIFECYCLE_INDEX_FILE, LIFECYCLE_OPERATION_SCHEMA_VERSION,
    LifecycleOperation,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OperationIndex {
    /// `dcc_type|canonical-project` → owning operation id.
    #[serde(default)]
    operations: BTreeMap<String, String>,
}

/// Filesystem-backed store for lifecycle operation records.
#[derive(Debug, Clone)]
pub struct LifecycleStore {
    dir: PathBuf,
}

/// Held for the short launch transaction that checks for an existing owner,
/// spawns at most one process, and commits that owner's record.
pub struct LifecycleLock {
    file: File,
}

impl Drop for LifecycleLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

impl LifecycleStore {
    pub fn new(registry_dir: &Path) -> Self {
        Self {
            dir: registry_dir.join(LIFECYCLE_DIR_NAME),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Acquire the per-DCC/project launch transaction lock without blocking a
    /// Tokio worker. This lock is released as soon as the winning process is
    /// persisted, before registration or readiness waits begin.
    pub async fn acquire_launch_lock(
        &self,
        dcc_type: &str,
        project: &Path,
        timeout: Duration,
        interval: Duration,
    ) -> anyhow::Result<Option<LifecycleLock>> {
        self.create_dir()?;
        // Case aliases on a case-insensitive volume must contend on one lock.
        // Distinct case-sensitive directories still have separate owner records.
        let binding = binding_key(dcc_type, project).to_ascii_lowercase();
        let digest = Sha256::digest(binding.as_bytes());
        let suffix = digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = self.dir.join(format!("launch-{suffix}.lock"));
        let file = open_lock_file(&path)?;
        let started = Instant::now();
        loop {
            match FileExt::try_lock(&file) {
                Ok(()) => return Ok(Some(LifecycleLock { file })),
                Err(TryLockError::WouldBlock) => {
                    let elapsed = started.elapsed();
                    if elapsed >= timeout {
                        return Ok(None);
                    }
                    let remaining = timeout - elapsed;
                    tokio::time::sleep(interval.max(Duration::from_millis(10)).min(remaining))
                        .await;
                }
                Err(TryLockError::Error(error)) => {
                    return Err(anyhow::Error::new(error)
                        .context(format!("locking lifecycle launch file {}", path.display())));
                }
            }
        }
    }

    /// Persist `operation` and bind it to its `dcc_type|project` key.
    pub fn save(&self, operation: &LifecycleOperation) -> anyhow::Result<()> {
        self.save_record(operation)?;

        // Different projects use different launch locks. A registry-wide lock
        // bounds only the short index read-modify-write so neither process can
        // erase the other's binding.
        let _index_lock = self.lock_index()?;
        let mut index = self.read_index()?;
        let key = binding_key(&operation.dcc_type, &operation.project);
        // Older indices folded the project path on every filesystem. Preserve
        // a distinct project's legacy owner before replacing a colliding key.
        if let Some(previous_id) = index.operations.get(&key)
            && previous_id != &operation.operation_id
            && let Some(previous) = self.load(previous_id)?
            && !crate::application::instance_launch::same_path(
                &previous.project,
                &operation.project,
            )
        {
            index
                .operations
                .entry(binding_key(&previous.dcc_type, &previous.project))
                .or_insert(previous.operation_id);
        }
        index.operations.insert(key, operation.operation_id.clone());
        self.write_index(&index)?;
        Ok(())
    }

    /// Persist an operation without changing the owning-operation index.
    ///
    /// Reuse/convergence requests are observations of an existing instance;
    /// they must not replace the operation that owns the launched process.
    pub fn save_unbound(&self, operation: &LifecycleOperation) -> anyhow::Result<()> {
        self.save_record(operation)
    }

    /// Keep a diagnostic record after a definitive spawn failure. Only the
    /// launcher holding the project lock may release its own index entry.
    pub(super) fn release_failed_launch(
        &self,
        operation: &LifecycleOperation,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !operation.owned
                && !operation.launched
                && operation.pid.is_none()
                && operation.instance_id.is_none(),
            "cannot release an operation with a running host"
        );
        let _index_lock = self.lock_index()?;
        let mut index = self.read_index()?;
        let key = binding_key(&operation.dcc_type, &operation.project);
        // Always persist the diagnostic record: the caller reports a launch
        // failure, and a superseded request may currently own the index entry.
        // Only the index removal is restricted to the op holding the binding.
        self.save_record(operation)?;
        if index.operations.get(&key) == Some(&operation.operation_id) {
            index.operations.remove(&key);
            self.write_index(&index)?;
        }
        Ok(())
    }

    fn save_record(&self, operation: &LifecycleOperation) -> anyhow::Result<()> {
        self.create_dir()?;
        let path = self.operation_path(&operation.operation_id);
        write_json_atomic(&path, operation)
    }

    pub fn load(&self, operation_id: &str) -> anyhow::Result<Option<LifecycleOperation>> {
        let path = self.operation_path(operation_id);
        if !path.is_file() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading lifecycle operation {}", path.display()))?;
        let operation: LifecycleOperation = serde_json::from_str(&raw)
            .with_context(|| format!("parsing lifecycle operation {}", path.display()))?;
        if operation.schema_version > LIFECYCLE_OPERATION_SCHEMA_VERSION {
            anyhow::bail!(
                "lifecycle operation {} uses schema_version {} newer than the supported {}",
                operation_id,
                operation.schema_version,
                LIFECYCLE_OPERATION_SCHEMA_VERSION
            );
        }
        Ok(Some(operation))
    }

    /// Owning operation recorded for `dcc_type` + `project`, when it still
    /// points at a stored record.
    pub fn find_owned(
        &self,
        dcc_type: &str,
        project: &Path,
    ) -> anyhow::Result<Option<LifecycleOperation>> {
        let index = self.read_index()?;
        if let Some(operation_id) = index.operations.get(&binding_key(dcc_type, project))
            && let Some(operation) = self.load(operation_id)?
            && crate::application::instance_launch::same_path(&operation.project, project)
        {
            return Ok(Some(operation));
        }
        // Records store the canonical project path, so a caller that passes a
        // non-canonical (or differently-prefixed) path still has to find its
        // operation: fall back to a path comparison instead of only key lookup.
        for operation_id in index.operations.values() {
            let Some(operation) = self.load(operation_id)? else {
                continue;
            };
            if operation.dcc_type.eq_ignore_ascii_case(dcc_type)
                && crate::application::instance_launch::same_path(&operation.project, project)
            {
                return Ok(Some(operation));
            }
        }
        Ok(None)
    }

    fn operation_path(&self, operation_id: &str) -> PathBuf {
        self.dir.join(format!("{operation_id}.json"))
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join(LIFECYCLE_INDEX_FILE)
    }

    fn read_index(&self) -> anyhow::Result<OperationIndex> {
        let path = self.index_path();
        if !path.is_file() {
            return Ok(OperationIndex::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading lifecycle index {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("parsing lifecycle index {}", path.display()))
    }

    fn write_index(&self, index: &OperationIndex) -> anyhow::Result<()> {
        self.create_dir()?;
        write_json_atomic(&self.index_path(), index)
    }

    fn create_dir(&self) -> anyhow::Result<()> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating lifecycle dir {}", self.dir.display()))
    }

    fn lock_index(&self) -> anyhow::Result<LifecycleLock> {
        self.create_dir()?;
        let path = self.dir.join("index.lock");
        let file = open_lock_file(&path)?;
        FileExt::lock(&file)
            .with_context(|| format!("locking lifecycle index file {}", path.display()))?;
        Ok(LifecycleLock { file })
    }
}

fn open_lock_file(path: &Path) -> anyhow::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening lifecycle lock file {}", path.display()))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("lifecycle file has no parent: {}", path.display()))?;
    let mut temporary = NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary lifecycle file in {}", parent.display()))?;
    let encoded = serde_json::to_vec_pretty(value)
        .with_context(|| format!("encoding lifecycle file {}", path.display()))?;
    temporary
        .write_all(&encoded)
        .with_context(|| format!("writing temporary lifecycle file for {}", path.display()))?;
    temporary
        .write_all(b"\n")
        .with_context(|| format!("finishing temporary lifecycle file for {}", path.display()))?;
    temporary
        .as_file()
        .sync_all()
        .with_context(|| format!("syncing temporary lifecycle file for {}", path.display()))?;
    atomic_file::replace(temporary, path)
        .with_context(|| format!("committing lifecycle file {}", path.display()))
}

/// Stable key binding one DCC type + project to one owning operation.
pub fn binding_key(dcc_type: &str, project: &Path) -> String {
    format!(
        "{}|{}",
        dcc_type.trim().to_ascii_lowercase(),
        project.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::start_instance::BlockingState;
    use std::sync::{Arc, Barrier};
    use std::thread;

    fn operation(id: &str, dcc_type: &str, project: &Path) -> LifecycleOperation {
        LifecycleOperation::new(
            id,
            dcc_type,
            project,
            Path::new("/opt/unity/Editor/Unity"),
            None,
        )
    }

    #[test]
    fn save_then_find_owned_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");

        store.save(&operation("op-1", "unity", &project)).unwrap();

        let found = store.find_owned("unity", &project).unwrap().unwrap();
        assert_eq!(found.operation_id, "op-1");
        assert_eq!(found.dcc_type, "unity");
    }

    #[test]
    fn binding_is_case_insensitive_on_dcc_type() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");
        store.save(&operation("op-1", "Unity", &project)).unwrap();

        assert!(store.find_owned("unity", &project).unwrap().is_some());
    }

    #[test]
    fn legacy_folded_key_does_not_select_or_overwrite_a_distinct_project() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("Pack");
        let lower = dir.path().join("pack");
        fs::create_dir(&upper).unwrap();
        if lower.exists() {
            assert!(crate::application::instance_launch::same_path(
                &upper, &lower
            ));
            return;
        }
        fs::create_dir(&lower).unwrap();
        let store = LifecycleStore::new(dir.path());
        let original = operation("upper-op", "maya", &upper);
        store.save_unbound(&original).unwrap();
        let mut legacy = OperationIndex::default();
        legacy.operations.insert(
            binding_key("maya", &upper).to_ascii_lowercase(),
            original.operation_id,
        );
        store.write_index(&legacy).unwrap();
        assert!(store.find_owned("maya", &lower).unwrap().is_none());
        assert_eq!(
            store
                .find_owned("maya", &upper)
                .unwrap()
                .unwrap()
                .operation_id,
            "upper-op"
        );

        store.save(&operation("lower-op", "maya", &lower)).unwrap();
        assert_eq!(
            store
                .find_owned("maya", &upper)
                .unwrap()
                .unwrap()
                .operation_id,
            "upper-op"
        );
        assert_eq!(
            store
                .find_owned("maya", &lower)
                .unwrap()
                .unwrap()
                .operation_id,
            "lower-op"
        );
    }

    #[test]
    fn different_projects_get_different_owners() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let first = dir.path().join("One");
        let second = dir.path().join("Two");
        store.save(&operation("op-1", "unity", &first)).unwrap();
        store.save(&operation("op-2", "unity", &second)).unwrap();

        assert_eq!(
            store
                .find_owned("unity", &first)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-1"
        );
        assert_eq!(
            store
                .find_owned("unity", &second)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-2"
        );
    }

    #[test]
    fn load_returns_none_for_unknown_operations() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());

        assert!(store.load("missing").unwrap().is_none());
    }

    /// A superseded launcher must still leave its definitive `launch_failed`
    /// diagnostic on disk, even though another operation now owns the index.
    #[test]
    fn release_failed_launch_keeps_record_when_superseded() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");
        let failed = operation("failed-op", "unity", &project);
        store.save(&failed).unwrap();

        // An earlier request writes its reservation after the failed launcher
        // wrote its own, taking over the index binding.
        let superseding = operation("superseding-op", "unity", &project);
        store.save(&superseding).unwrap();

        // The caller sets the diagnostic state before releasing the launch.
        let mut failed_with_state = failed.clone();
        failed_with_state.blocking_state = Some(BlockingState::LaunchFailed.as_str().to_owned());
        store.release_failed_launch(&failed_with_state).unwrap();

        // The failed launcher's diagnostic record is always persisted, even
        // though the index now names a different operation.
        assert_eq!(
            store.load("failed-op").unwrap().unwrap().blocking_state,
            failed_with_state.blocking_state
        );

        // Only the superseding operation remains the durable owner.
        let owner = store.find_owned("unity", &project).unwrap().unwrap();
        assert_eq!(owner.operation_id, "superseding-op");
    }

    /// Reproduces the late-timeout race: request A commits its owner, releases
    /// the launch lock, and only then writes its registration-timeout state.
    /// Meanwhile request B has taken over the binding and spawned a process.
    /// A's terminal write must not rebind the index, or a third request would
    /// see A's stale (dead) owner and spawn yet another host.
    #[test]
    fn late_timeout_write_does_not_rebind_a_newer_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("MyProject");

        // Request A wins first: reservation, pid commit, lock release.
        let mut a = operation("op-a", "unity", &project);
        a.launched = true;
        a.owned = true;
        a.pid = Some(111);
        store.save(&a).unwrap();
        assert_eq!(
            store
                .find_owned("unity", &project)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-a"
        );

        // Request B takes over: its pid commit re-claims the binding.
        let mut b = operation("op-b", "unity", &project);
        b.launched = true;
        b.owned = true;
        b.pid = Some(222);
        store.save(&b).unwrap();
        assert_eq!(
            store
                .find_owned("unity", &project)
                .unwrap()
                .unwrap()
                .operation_id,
            "op-b"
        );

        // A's registration times out after B owns the binding. The caller's
        // post-lock terminal write persists only the record, never the index.
        a.blocking_state = Some(BlockingState::Timeout.as_str().to_owned());
        store.save_unbound(&a).unwrap();

        let owner = store.find_owned("unity", &project).unwrap().unwrap();
        assert_eq!(
            owner.operation_id, "op-b",
            "A's late timeout record must not replace B's live owner"
        );
        assert_eq!(owner.pid, Some(222));
        // A's diagnostic record is still durable for inspection.
        assert_eq!(
            store.load("op-a").unwrap().unwrap().blocking_state,
            Some(BlockingState::Timeout.as_str().to_owned())
        );
    }

    #[test]
    fn concurrent_project_saves_preserve_every_index_binding() {
        const WRITERS: usize = 24;

        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut threads = Vec::new();
        for index in 0..WRITERS {
            let store = store.clone();
            let barrier = Arc::clone(&barrier);
            let root = dir.path().to_path_buf();
            threads.push(thread::spawn(move || {
                let project = root.join(format!("Project-{index}"));
                let operation = operation(&format!("op-{index}"), "unity", &project);
                barrier.wait();
                store.save(&operation).unwrap();
                project
            }));
        }

        let projects = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        for (index, project) in projects.into_iter().enumerate() {
            assert_eq!(
                store
                    .find_owned("unity", &project)
                    .unwrap()
                    .unwrap()
                    .operation_id,
                format!("op-{index}")
            );
        }
    }

    #[tokio::test]
    async fn launch_lock_wait_is_capped_by_the_remaining_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let store = LifecycleStore::new(dir.path());
        let project = dir.path().join("Project");
        let _held = store
            .acquire_launch_lock(
                "unity",
                &project,
                Duration::from_secs(1),
                Duration::from_millis(10),
            )
            .await
            .unwrap()
            .expect("initial launch lock");

        let started = Instant::now();
        let contended = store
            .acquire_launch_lock(
                "unity",
                &project,
                Duration::from_millis(75),
                Duration::from_secs(10),
            )
            .await
            .unwrap();

        assert!(contended.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a long retry interval must not extend the caller's timeout"
        );
    }
}
