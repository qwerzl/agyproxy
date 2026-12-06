use super::*;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("agyproxy-keys-test-{}", random_hex().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("keys.json")
    }
    fn store(&self) -> Arc<KeyStore> {
        KeyStore::load(Some(self.path())).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn keys_survive_restart_and_revocation_without_storing_the_secret() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let token = store.create("  My editor  ").await.unwrap();
    assert!(store.accepts(&token));
    assert!(!store.accepts("incorrect"));
    assert_eq!(store.list()[0].name, "My editor");
    let stored = fs::read_to_string(fixture.path()).unwrap();
    assert!(!stored.contains(&token));
    assert!(
        !serde_json::to_string(&store.list())
            .unwrap()
            .contains("digest")
    );
    let restored = fixture.store();
    assert!(restored.accepts(&token));
    restored
        .revoke(restored.list()[0].id.clone())
        .await
        .unwrap();
    assert!(!restored.accepts(&token));
    assert!(!fixture.store().accepts(&token));
    assert!(fixture.store().list()[0].revoked_at.is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(fixture.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn concurrent_changes_do_not_lose_keys_or_restore_revoked_keys() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let original = store.create("Original").await.unwrap();
    let id = store.list()[0].id.clone();
    let mut jobs = tokio::task::JoinSet::new();
    for index in 0..8 {
        let store = Arc::clone(&store);
        jobs.spawn(async move { store.create(&format!("App {index}")).await.unwrap() });
    }
    store.revoke(id).await.unwrap();
    while let Some(token) = jobs.join_next().await {
        assert!(store.accepts(&token.unwrap()));
    }
    assert_eq!(fixture.store().list().len(), 9);
    assert!(!fixture.store().accepts(&original));
}

#[tokio::test]
async fn disk_failure_does_not_publish_unpersisted_changes() {
    let fixture = Fixture::new();
    let store = fixture.store();
    let token = store
        .create("Keep until revocation succeeds")
        .await
        .unwrap();
    let id = store.list()[0].id.clone();
    let moved = fixture.0.with_extension("moved");
    fs::rename(&fixture.0, &moved).unwrap();
    assert!(store.create("Cannot save").await.is_err());
    assert!(store.revoke(id).await.is_err());
    assert!(store.accepts(&token));
    assert_eq!(store.list().len(), 1);
    fs::rename(moved, &fixture.0).unwrap();
}

#[tokio::test]
async fn invalid_names_and_corrupt_or_disabled_stores_fail_closed() {
    let fixture = Fixture::new();
    let store = fixture.store();
    for name in ["".to_string(), "x".repeat(81), "bad\nname".to_string()] {
        assert!(store.create(&name).await.is_err());
    }
    let disabled = KeyStore::load(None).unwrap();
    assert!(disabled.create("No file configured").await.is_err());
    assert!(!disabled.accepts("anything"));
    fs::write(fixture.path(), b"not valid JSON").unwrap();
    assert!(KeyStore::load(Some(fixture.path())).is_err());
}
