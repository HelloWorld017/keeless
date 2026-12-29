use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keeless_kdbx::{
    initialize_database_key, open_database_with_key, rekey_database, save_database,
    CompositeCredentials, CompositeKey, Database, DatabaseVersion, DateInstant, Entry, Group,
    IconImageCustom, NodeId, ProtectedString, RekeyOptions,
};
use keeless_sync::{
    ByteRange, FileHandle, FileMetadata, RemoteFile, RetryPolicy, Revision, StorageError,
    StorageErrorKind, StorageFuture, StorageProvider, SyncError, SyncOptions, WriteCondition,
    WriteOutcome,
};

#[derive(Default)]
struct MemoryState {
    files: HashMap<String, (Vec<u8>, u64)>,
    forced_conflicts: usize,
    write_error: Option<StorageErrorKind>,
    writes: usize,
}

#[derive(Default)]
struct MemoryStorage {
    state: Mutex<MemoryState>,
}

impl MemoryStorage {
    fn put(&self, path: &str, bytes: Vec<u8>) {
        let mut state = self.state.lock().unwrap();
        let revision = state
            .files
            .get(path)
            .map_or(1, |(_, revision)| revision + 1);
        state.files.insert(path.to_string(), (bytes, revision));
    }

    fn bytes(&self, path: &str) -> Vec<u8> {
        self.state.lock().unwrap().files[path].0.clone()
    }

    fn force_conflicts(&self, count: usize) {
        self.state.lock().unwrap().forced_conflicts = count;
    }

    fn fail_writes_with(&self, kind: StorageErrorKind) {
        self.state.lock().unwrap().write_error = Some(kind);
    }

    fn writes(&self) -> usize {
        self.state.lock().unwrap().writes
    }
}

impl StorageProvider for MemoryStorage {
    fn read<'a>(
        &'a self,
        path: &'a str,
        range: Option<ByteRange>,
    ) -> StorageFuture<'a, Result<RemoteFile, StorageError>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let (bytes, revision) = state.files.get(path).ok_or_else(|| {
                StorageError::new(StorageErrorKind::NotFound, format!("missing {path}"))
            })?;
            let bytes = if let Some(range) = range {
                let start = range.start as usize;
                let end = (range.end as usize + 1).min(bytes.len());
                bytes[start.min(bytes.len())..end.max(start.min(bytes.len()))].to_vec()
            } else {
                bytes.clone()
            };
            Ok(RemoteFile {
                metadata: FileMetadata {
                    size: bytes.len() as u64,
                    revision: Some(Revision::StrongEtag(format!("\"{revision}\""))),
                    last_modified: None,
                },
                bytes,
            })
        })
    }

    fn stat<'a>(
        &'a self,
        path: &'a str,
    ) -> StorageFuture<'a, Result<Option<FileMetadata>, StorageError>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            Ok(state.files.get(path).map(|(bytes, revision)| FileMetadata {
                size: bytes.len() as u64,
                revision: Some(Revision::StrongEtag(format!("\"{revision}\""))),
                last_modified: None,
            }))
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a str,
        bytes: Vec<u8>,
        condition: WriteCondition,
    ) -> StorageFuture<'a, Result<WriteOutcome, StorageError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.writes += 1;
            if let Some(kind) = state.write_error {
                return Err(StorageError::new(kind, "forced write failure"));
            }
            if state.forced_conflicts > 0 {
                state.forced_conflicts -= 1;
                return Ok(WriteOutcome::Conflict);
            }
            let matches = match (&condition, state.files.get(path)) {
                (WriteCondition::Unconditional, _) => true,
                (WriteCondition::MustNotExist, None) => true,
                (WriteCondition::MustNotExist, Some(_)) => false,
                (WriteCondition::MustMatch(Revision::StrongEtag(expected)), Some((_, current))) => {
                    expected == &format!("\"{current}\"")
                }
                (WriteCondition::MustMatch(Revision::LastModified(_)), _) => false,
                (WriteCondition::MustMatch(_), None) => false,
            };
            if !matches {
                return Ok(WriteOutcome::Conflict);
            }

            let revision = state
                .files
                .get(path)
                .map_or(1, |(_, revision)| revision + 1);
            state.files.insert(path.to_string(), (bytes, revision));
            Ok(WriteOutcome::Applied {
                revision: Some(Revision::StrongEtag(format!("\"{revision}\""))),
            })
        })
    }

    fn delete<'a>(&'a self, path: &'a str) -> StorageFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            self.state.lock().unwrap().files.remove(path);
            Ok(())
        })
    }
}

fn options(max_retries: usize) -> SyncOptions {
    SyncOptions {
        retry_policy: RetryPolicy {
            max_retries,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        },
        ..SyncOptions::default()
    }
}

fn database_with_entry(title: &str) -> (Database, NodeId) {
    let mut database = Database::new(DatabaseVersion::KDBX4);
    let root_id = NodeId::new_uuid();
    let mut root = Group::new(root_id);
    root.title = "Root".to_string();
    database.groups.insert(root_id, root);
    database.root_group_id = Some(root_id);

    let entry_id = NodeId::new_uuid();
    let mut entry = Entry::new(entry_id);
    entry.set_title(title);
    entry.last_modification_time = DateInstant::EpochMillis(1);
    assert!(database.add_entry(entry, &root_id));
    (database, entry_id)
}

fn encode(database: &Database, key: &CompositeKey) -> Vec<u8> {
    let mut bytes = Vec::new();
    save_database(&mut bytes, database, key).unwrap();
    bytes
}

fn fixture(
    storage: &MemoryStorage,
    database: &mut Database,
    credentials: &CompositeCredentials,
) -> CompositeKey {
    let key = initialize_database_key(database, credentials).unwrap();
    storage.put("vault.kdbx", encode(database, &key));
    key
}

#[tokio::test]
async fn rotated_key_state_is_prepared_before_local_or_remote_commit() {
    for dirty in [false, true] {
        let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
        let storage = Arc::new(MemoryStorage::default());
        let (mut database, _) = database_with_entry("base");
        let key = fixture(&storage, &mut database, &credentials);
        let mut handle = FileHandle::open_with_key(storage.clone(), "vault.kdbx", &key, options(0))
            .await
            .unwrap();
        if dirty {
            handle.database_mut().name = "local edit".into();
        }
        let checkpoint = handle.checkpoint_bytes().to_vec();
        let local_name = handle.database().name.clone();
        let next_key =
            rekey_database(&mut database, &key, &credentials, RekeyOptions::default()).unwrap();
        storage.put("vault.kdbx", encode(&database, &next_key));
        let remote_bytes = storage.bytes("vault.kdbx");
        let writes = storage.writes();

        let result = handle
            .sync_kdf_rotated_with_key_state(&key, &credentials, |_| {
                Err::<(), _>(SyncError::Storage(StorageError::new(
                    StorageErrorKind::Other,
                    "key state preparation failed",
                )))
            })
            .await;
        assert!(matches!(result, Err(SyncError::Storage(_))));
        assert_eq!(handle.checkpoint_bytes(), checkpoint);
        assert_eq!(handle.database().name, local_name);
        assert_eq!(handle.is_dirty(), dirty);
        assert_eq!(storage.bytes("vault.kdbx"), remote_bytes);
        assert_eq!(storage.writes(), writes);

        let (report, fingerprint) = handle
            .sync_kdf_rotated_with_key_state(&key, &credentials, |key| {
                Ok::<_, SyncError>(key.kdf_fingerprint())
            })
            .await
            .unwrap();
        assert_eq!(fingerprint, next_key.kdf_fingerprint());
        assert!(report.downloaded);
        assert_eq!(report.uploaded, dirty);
        assert!(!handle.is_dirty());
    }
}

#[tokio::test]
async fn prepared_rotation_retries_conflicts_and_recovers_a_write_with_a_lost_response() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let mut handle = FileHandle::open_with_key(storage.clone(), "vault.kdbx", &key, options(1))
        .await
        .unwrap();
    handle
        .database_mut()
        .set_entry_field(
            &key,
            &entry_id,
            &keeless_kdbx::EntryFieldSelector::Password,
            "local secret",
            true,
        )
        .unwrap();
    let checkpoint = handle.checkpoint_bytes().to_vec();
    let mut rotated_remote = database.clone();
    let next_key = rekey_database(
        &mut rotated_remote,
        &key,
        &credentials,
        RekeyOptions::default(),
    )
    .unwrap();
    let parameters = rotated_remote.kdf_parameters.clone().unwrap();

    storage.force_conflicts(2);
    assert!(matches!(
        handle.rotate_kdf(&key, &next_key, &parameters).await,
        Err(SyncError::RetryExhausted { attempts: 2 })
    ));
    assert_eq!(handle.checkpoint_bytes(), checkpoint);
    assert!(handle.is_dirty());
    assert!(handle
        .database()
        .kdf_parameters
        .as_ref()
        .is_some_and(|parameters| key.matches(parameters)));

    // Simulate a previous prepared-key write whose acknowledgement was lost.
    // Its independent remote edit must still be merged with protected local data.
    rotated_remote.name = "remote edit".into();
    storage.put("vault.kdbx", encode(&rotated_remote, &next_key));
    storage.force_conflicts(1);
    let report = handle
        .rotate_kdf(&key, &next_key, &parameters)
        .await
        .unwrap();
    assert_eq!(report.attempts, 2);
    assert!(report.uploaded && report.downloaded);
    assert!(!handle.is_dirty());
    let saved = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &next_key).unwrap();
    assert_eq!(saved.name, "remote edit");
    assert_eq!(
        saved
            .with_entry_field(
                &next_key,
                &entry_id,
                &keeless_kdbx::EntryFieldSelector::Password,
                str::to_string
            )
            .unwrap(),
        "local secret"
    );
}

#[tokio::test]
async fn concurrent_sync_deduplicates_separately_opened_protected_history() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("current");
    let entry = database.entries.get_mut(&entry_id).unwrap();
    entry.set_password(ProtectedString::new_protected("current secret"));
    let mut old = entry.clone();
    old.set_title("old");
    old.set_password(ProtectedString::new_protected("first secret"));
    let mut other = old.clone();
    other.set_password(ProtectedString::new_protected("second secret"));
    entry.history = vec![old, other];
    let key = fixture(&storage, &mut database, &credentials);

    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();
    for iteration in 0..2 {
        handle.database_mut().name = format!("local {iteration}");
        let remote = open_database_with_key(&storage.bytes("vault.kdbx"), &key).unwrap();
        storage.put("vault.kdbx", encode(&remote, &key));

        let report = handle.sync(&key).await.unwrap();
        assert!(report.downloaded && report.uploaded);
        let entry = &handle.database().entries[&entry_id];
        assert_eq!(entry.history.len(), 2);
        assert!(entry.history.iter().all(|old| old.title().as_str() == "old"));
    }
}

#[tokio::test]
async fn open_syncs_local_changes_with_cas() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);

    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();
    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("local");
    assert!(handle.is_dirty());

    let report = handle.sync(&key).await.unwrap();
    assert!(report.uploaded);
    assert!(!report.downloaded);
    assert_eq!(report.attempts, 1);

    let saved = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    assert_eq!(saved.entries[&entry_id].title().as_str(), "local");
}

#[tokio::test]
async fn sync_three_way_merges_independent_local_and_remote_changes() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, first_id) = database_with_entry("first");
    let root_id = database.root_group_id.unwrap();
    let second_id = NodeId::new_uuid();
    let mut second = Entry::new(second_id);
    second.set_title("second");
    second.last_modification_time = DateInstant::EpochMillis(1);
    assert!(database.add_entry(second, &root_id));
    let key = fixture(&storage, &mut database, &credentials);

    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();
    let local = handle.database_mut().entries.get_mut(&first_id).unwrap();
    local.set_title("local first");
    local.last_modification_time = DateInstant::EpochMillis(10);

    let remote_bytes = storage.bytes("vault.kdbx");
    let mut remote = open_database_with_key(remote_bytes.as_slice(), &key).unwrap();
    let remote_entry = remote.entries.get_mut(&second_id).unwrap();
    remote_entry.set_title("remote second");
    remote_entry.last_modification_time = DateInstant::EpochMillis(20);
    storage.put("vault.kdbx", encode(&remote, &key));

    let report = handle.sync(&key).await.unwrap();
    assert!(report.uploaded);
    assert!(report.downloaded);
    assert_eq!(
        handle.database().entries[&first_id].title().as_str(),
        "local first"
    );
    assert_eq!(
        handle.database().entries[&second_id].title().as_str(),
        "remote second"
    );
}

#[tokio::test]
async fn sync_retries_from_the_original_local_snapshot() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();
    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("local");
    storage.force_conflicts(1);

    let report = handle.sync(&key).await.unwrap();
    assert_eq!(report.attempts, 2);
    assert_eq!(storage.writes(), 2);
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "local"
    );
}

#[tokio::test]
async fn sync_pulls_remote_changes_without_rewriting_an_unmodified_local_file() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();

    let mut remote = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    remote
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("remote");
    storage.put("vault.kdbx", encode(&remote, &key));

    let report = handle.sync(&key).await.unwrap();
    assert!(report.downloaded);
    assert!(!report.uploaded);
    assert_eq!(storage.writes(), 0);
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "remote"
    );
}

#[tokio::test]
async fn sync_rejects_a_different_root_group_without_replacing_clean_state() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("local");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(0))
        .await
        .unwrap();
    let checkpoint = handle.checkpoint_bytes().to_vec();
    let revision = handle.checkpoint_revision().cloned();

    let (mut remote, remote_entry_id) = database_with_entry("remote");
    remote.kdf_parameters = database.kdf_parameters.clone();
    storage.put("vault.kdbx", encode(&remote, &key));

    let error = handle.sync(&key).await.unwrap_err();

    assert!(matches!(error, SyncError::RootGroupMismatch));
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "local"
    );
    assert!(!handle.database().entries.contains_key(&remote_entry_id));
    assert_eq!(handle.checkpoint_bytes(), checkpoint);
    assert_eq!(handle.checkpoint_revision(), revision.as_ref());
    assert!(!handle.is_dirty());
    assert_eq!(storage.writes(), 0);
}

#[tokio::test]
async fn sync_rejects_a_different_root_group_without_merging_dirty_state() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(0))
        .await
        .unwrap();
    let checkpoint = handle.checkpoint_bytes().to_vec();
    let revision = handle.checkpoint_revision().cloned();
    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("local");

    let (mut remote, remote_entry_id) = database_with_entry("remote");
    remote.kdf_parameters = database.kdf_parameters.clone();
    storage.put("vault.kdbx", encode(&remote, &key));

    let error = handle.sync(&key).await.unwrap_err();

    assert!(matches!(error, SyncError::RootGroupMismatch));
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "local"
    );
    assert!(!handle.database().entries.contains_key(&remote_entry_id));
    assert_eq!(handle.checkpoint_bytes(), checkpoint);
    assert_eq!(handle.checkpoint_revision(), revision.as_ref());
    assert!(handle.is_dirty());
    assert_eq!(storage.writes(), 0);
}

#[tokio::test]
async fn metadata_merging_pulls_one_sided_changes_and_keeps_local_conflicts() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    database.name = "base name".to_string();
    database.custom_data.set("base", "value");
    let icon_id = *entry_id.as_uuid().unwrap();
    database.custom_icons.insert(
        icon_id,
        IconImageCustom::new(icon_id, b"base icon".to_vec()),
    );
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(2))
        .await
        .unwrap();

    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("local entry");
    handle.database_mut().custom_data.set("local", "value");
    let mut remote = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    remote.name = "remote name".to_string();
    remote.custom_data.set("remote", "value");
    remote.custom_icons.get_mut(&icon_id).unwrap().data = b"remote icon".to_vec();
    storage.put("vault.kdbx", encode(&remote, &key));
    handle.sync(&key).await.unwrap();
    assert_eq!(handle.database().name, "remote name");
    assert_eq!(handle.database().custom_data.get("local"), Some("value"));
    assert_eq!(handle.database().custom_data.get("remote"), Some("value"));
    assert_eq!(
        handle.database().custom_icons[&icon_id].data,
        b"remote icon"
    );
    let persisted = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    assert_eq!(
        handle.database().kdf_parameters,
        persisted.kdf_parameters,
        "in-memory KDF must match the representation written to the checkpoint"
    );

    handle.database_mut().name = "local conflict".to_string();
    handle.database_mut().custom_icons.remove(&icon_id);
    let mut remote = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    remote.name = "remote conflict".to_string();
    remote.custom_icons.get_mut(&icon_id).unwrap().data = b"remote conflict icon".to_vec();
    storage.put("vault.kdbx", encode(&remote, &key));
    handle.sync(&key).await.unwrap();
    assert_eq!(handle.database().name, "local conflict");
    assert!(!handle.database().custom_icons.contains_key(&icon_id));
}

#[tokio::test]
async fn retry_exhaustion_preserves_the_local_database_and_checkpoint() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(1))
        .await
        .unwrap();
    let original_revision = handle.checkpoint_revision().cloned();
    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("unsaved");
    storage.force_conflicts(2);

    let error = handle.sync(&key).await.unwrap_err();
    assert!(matches!(error, SyncError::RetryExhausted { attempts: 2 }));
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "unsaved"
    );
    assert_eq!(handle.checkpoint_revision(), original_revision.as_ref());
    assert!(handle.is_dirty());
}

#[tokio::test]
async fn unsupported_write_preserves_the_local_database_and_checkpoint() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(0))
        .await
        .unwrap();
    let original_revision = handle.checkpoint_revision().cloned();
    handle
        .database_mut()
        .entries
        .get_mut(&entry_id)
        .unwrap()
        .set_title("unsaved");
    storage.fail_writes_with(StorageErrorKind::Unsupported);

    let error = handle.sync(&key).await.unwrap_err();
    assert!(matches!(
        error,
        SyncError::Storage(error) if error.kind() == StorageErrorKind::Unsupported
    ));
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "unsaved"
    );
    assert_eq!(handle.checkpoint_revision(), original_revision.as_ref());
    assert!(handle.is_dirty());
}

#[tokio::test]
async fn atomic_change_marks_dirty_only_when_changed() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, entry_id) = database_with_entry("base");
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage;
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(0))
        .await
        .unwrap();

    assert!(!handle.apply_update::<()>(|_| Ok(false)).unwrap());
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "base"
    );
    assert!(!handle.is_dirty());
    let error = handle.apply_update::<&str>(|_| Err("failed")).unwrap_err();
    assert_eq!(error, "failed");
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "base"
    );
    assert!(!handle.is_dirty());

    assert!(handle
        .apply_update::<()>(|database| {
            database
                .entries
                .get_mut(&entry_id)
                .unwrap()
                .set_title("changed");
            Ok(true)
        })
        .unwrap());
    assert_eq!(
        handle.database().entries[&entry_id].title().as_str(),
        "changed"
    );
    assert!(handle.is_dirty());
}

#[tokio::test]
async fn create_writes_a_new_remote_file() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut local, local_id) = database_with_entry("local");
    let key = initialize_database_key(&mut local, &credentials).unwrap();
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let handle = FileHandle::create(provider, "vault.kdbx", local, &key, options(2))
        .await
        .unwrap();

    assert!(handle.database().entries.contains_key(&local_id));
    let persisted = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    assert!(persisted.entries.contains_key(&local_id));
    assert_eq!(storage.writes(), 1);
}

#[tokio::test]
async fn create_does_not_overwrite_an_existing_remote_file() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut remote, remote_id) = database_with_entry("remote");
    let key = fixture(&storage, &mut remote, &credentials);

    let (mut local, _) = database_with_entry("local");
    let local_key = initialize_database_key(&mut local, &credentials).unwrap();
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let error = FileHandle::create(provider, "vault.kdbx", local, &local_key, options(2))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Storage(error) if error.kind() == StorageErrorKind::AlreadyExists
    ));
    let persisted = open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &key).unwrap();
    assert!(persisted.entries.contains_key(&remote_id));
    assert_eq!(storage.writes(), 1);
}

#[tokio::test]
async fn file_handle_debug_does_not_expose_database_contents() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, _) = database_with_entry("sensitive title");
    database.name = "sensitive database name".to_string();
    let key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage;
    let handle = FileHandle::open_with_key(provider, "vault.kdbx", &key, options(0))
        .await
        .unwrap();

    let debug = format!("{handle:?}");
    assert!(!debug.contains("sensitive title"));
    assert!(!debug.contains("sensitive database name"));
}

#[tokio::test]
async fn sync_kdf_rotation_requires_credentials_then_downloads_clean_remote() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, _) = database_with_entry("base");
    let old_key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &old_key, options(0))
        .await
        .unwrap();

    let mut remote =
        open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &old_key).unwrap();
    let remote_key =
        rekey_database(&mut remote, &old_key, &credentials, RekeyOptions::default()).unwrap();
    storage.put("vault.kdbx", encode(&remote, &remote_key));

    assert!(matches!(
        handle.sync(&old_key).await,
        Err(SyncError::CredentialsRequired)
    ));
    let (report, new_key) = handle
        .sync_kdf_rotated(&old_key, &credentials)
        .await
        .unwrap();

    assert!(report.downloaded);
    assert!(!report.uploaded);
    assert_ne!(old_key.kdf_fingerprint(), new_key.kdf_fingerprint());
    let persisted = storage.bytes("vault.kdbx");
    assert!(matches!(
        open_database_with_key(persisted.as_slice(), &old_key),
        Err(keeless_kdbx::DatabaseError::KdfParametersMismatch)
    ));
    open_database_with_key(persisted.as_slice(), &new_key).unwrap();
}

#[tokio::test]
async fn sync_kdf_rotation_merges_dirty_local_and_rekeyed_remote_changes() {
    let credentials = CompositeCredentials::new().with_password(b"test").unwrap();
    let storage = Arc::new(MemoryStorage::default());
    let (mut database, local_id) = database_with_entry("local base");
    let root_id = database.root_group_id.unwrap();
    let remote_id = NodeId::new_uuid();
    let mut remote_entry = Entry::new(remote_id);
    remote_entry.set_title("remote base");
    remote_entry.last_modification_time = DateInstant::EpochMillis(1);
    assert!(database.add_entry(remote_entry, &root_id));
    let old_key = fixture(&storage, &mut database, &credentials);
    let provider: Arc<dyn StorageProvider> = storage.clone();
    let mut handle = FileHandle::open_with_key(provider, "vault.kdbx", &old_key, options(0))
        .await
        .unwrap();
    handle
        .database_mut()
        .entries
        .get_mut(&local_id)
        .unwrap()
        .set_title("local changed");

    let mut remote =
        open_database_with_key(storage.bytes("vault.kdbx").as_slice(), &old_key).unwrap();
    remote
        .entries
        .get_mut(&remote_id)
        .unwrap()
        .set_title("remote changed");
    let remote_key =
        rekey_database(&mut remote, &old_key, &credentials, RekeyOptions::default()).unwrap();
    storage.put("vault.kdbx", encode(&remote, &remote_key));

    let (report, new_key) = handle
        .sync_kdf_rotated(&old_key, &credentials)
        .await
        .unwrap();

    assert!(report.downloaded);
    assert!(report.uploaded);
    assert!(!handle.is_dirty());
    assert_ne!(old_key.kdf_fingerprint(), new_key.kdf_fingerprint());
    assert_eq!(
        handle.database().entries[&local_id].title().as_str(),
        "local changed"
    );
    assert_eq!(
        handle.database().entries[&remote_id].title().as_str(),
        "remote changed"
    );
    let persisted = storage.bytes("vault.kdbx");
    assert!(matches!(
        open_database_with_key(persisted.as_slice(), &old_key),
        Err(keeless_kdbx::DatabaseError::KdfParametersMismatch)
    ));
    let persisted = open_database_with_key(persisted.as_slice(), &new_key).unwrap();
    assert_eq!(
        persisted.entries[&local_id].title().as_str(),
        "local changed"
    );
    assert_eq!(
        persisted.entries[&remote_id].title().as_str(),
        "remote changed"
    );
}
