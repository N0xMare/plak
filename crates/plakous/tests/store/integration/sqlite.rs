#![allow(clippy::expect_used, reason = "test fixtures fail at exact lines")]

use rusqlite::Connection;

const BUNDLED_SQLITE_VERSION: &str = "3.54.0";
const BUNDLED_SQLITE_SOURCE_ID: &str =
    "2026-10-09 15:46:58 be8d059e9a49089ab2dce5ed26dd87aaf598fdc5fbe0b107c0dd758464bcd5e3";
const BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS: [&str; 4] = [
    "DEFAULT_FOREIGN_KEYS",
    "ENABLE_API_ARMOR",
    "THREADSAFE=1",
    "USE_URI",
];

#[test]
fn runtime_is_the_reviewed_fixed_bundled_sqlite() {
    let connection = Connection::open_in_memory().expect("embedded SQLite");
    let (version, source_id): (String, String) = connection
        .query_row("SELECT sqlite_version(), sqlite_source_id()", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("runtime identity");
    assert_eq!(version, BUNDLED_SQLITE_VERSION);
    assert_eq!(source_id, BUNDLED_SQLITE_SOURCE_ID);
    for option in BUNDLED_SQLITE_REQUIRED_COMPILE_OPTIONS {
        assert_eq!(
            connection
                .query_row("SELECT sqlite_compileoption_used(?1)", [option], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("compile option"),
            1,
            "missing reviewed bundled compile option {option}"
        );
    }
}
