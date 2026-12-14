use super::{Connection, OpenFlags, Storage, Store, VERSION};
use rusqlite::Error;
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};
use uuid::Uuid;

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bundled_sqlite_and_store_settings_match_the_storage_contract() {
    let folder = TestDirectory(
        std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("bridge-sqlite-{}", Uuid::new_v4())),
    );
    fs::DirBuilder::new().mode(0o700).create(&folder.0).unwrap();
    let database = folder.0.join("jobs.db");
    let storage: Storage = toml::from_str(&format!(
        "database = {:?}\nlog_directory = {:?}\nmax_bytes = 67108864\n",
        database.to_str().unwrap(),
        folder.0.to_str().unwrap(),
    ))
    .unwrap();
    let store = Store::open(&storage, "mock").unwrap();
    let symlink = folder.0.join("linked.db");
    std::os::unix::fs::symlink(&database, &symlink).unwrap();
    assert!(
        Connection::open_with_flags(
            &symlink,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .is_err()
    );
    let db = &store.db;
    let (version, source): (String, String) = db
        .query_row("SELECT sqlite_version(), sqlite_source_id()", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    let mut statement = db.prepare("PRAGMA compile_options").unwrap();
    let features: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    eprintln!("SQLite version={version}; source={source}");
    eprintln!("SQLite compile_options={}", features.join(","));
    assert_eq!(version, rusqlite::version());
    for feature in [
        "DEFAULT_FOREIGN_KEYS",
        "ENABLE_API_ARMOR",
        "ENABLE_FTS3",
        "ENABLE_FTS5",
        "ENABLE_LOAD_EXTENSION",
        "ENABLE_RTREE",
        "THREADSAFE=1",
    ] {
        assert!(features.iter().any(|option| option == feature), "{feature}");
    }
    assert!(!features.iter().any(|option| option == "OMIT_JSON"));

    let number = |pragma| {
        db.pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(number("user_version"), VERSION);
    assert_eq!(number("foreign_keys"), 1);
    assert_eq!(number("synchronous"), 2);
    assert_eq!(number("temp_store"), 2);
    assert_eq!(number("trusted_schema"), 0);
    assert_eq!(number("cache_spill"), 0);
    assert_eq!(number("mmap_size"), 0);
    assert_eq!(
        number("max_page_count"),
        storage.max_bytes as i64 / number("page_size")
    );
    assert_eq!(
        db.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert_eq!(
        db.query_row(
            "SELECT json_valid('{}'), json_extract('{\"code\":9}', '$.code')",
            [],
            |row| { Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)) }
        )
        .unwrap(),
        (1, 9)
    );
    let error = db
        .query_row(
            "SELECT load_extension(?1)",
            [folder.0.join("absent.sqlite-extension").to_str().unwrap()],
            |_| Ok(()),
        )
        .unwrap_err();
    assert!(
        matches!(error, Error::SqliteFailure(_, Some(ref detail)) if detail == "not authorized"),
        "{error:?}"
    );
}
