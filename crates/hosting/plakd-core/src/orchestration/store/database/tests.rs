use super::{SCHEMA, SCHEMA_OBJECTS, SCHEMA_VERSION, SubagentsDatabase};
use crate::orchestration::store::schema::GENERATION;

/// Identity golden for the semantic-move cohort's durable format.
#[test]
fn the_tree_schema_fingerprint_is_pinned() {
    assert_eq!(SCHEMA_VERSION, 40);
    assert_eq!(
        (GENERATION, SCHEMA.base_fingerprint),
        (
            40,
            "32fba8b7a3167067c21b98499bb42a7debb63c28ab47fdb0d7b1c0512118b35f"
        )
    );
}

#[test]
fn the_product_file_has_one_identity_and_both_authority_families() {
    let names: Vec<_> = SCHEMA_OBJECTS.iter().map(|(name, _)| *name).collect();
    assert_eq!(names[0], "product_schema");
    assert!(names.contains(&"agent_trees"));
    assert!(names.contains(&"sessions"));
    assert_eq!(
        names
            .iter()
            .filter(|name| name.ends_with("_schema"))
            .count(),
        1
    );
}

/// A fresh file is created, versioned, fingerprinted, and reopens clean.
#[test]
fn a_fresh_tree_database_is_versioned_and_reopens() {
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("product.sqlite3");
    SubagentsDatabase::open(&database).unwrap();
    let version: i64 = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("PRAGMA user_version", [], |row| row.get(0))
    .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    SubagentsDatabase::open(&database).expect("a current file reopens");
}

/// The admission steps are shared with the product store; the tree's
/// refusals keep their exact text.
#[test]
fn tree_admission_refusals_are_exact() {
    let base = SCHEMA.fingerprint();
    let refusal = |damage: &str| {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("product.sqlite3");
        if damage != "unversioned" {
            drop(SubagentsDatabase::open(&database).unwrap());
        }
        let connection = rusqlite::Connection::open(&database).unwrap();
        let damage_sql = match damage {
            "unversioned" | "shape" => "CREATE TABLE stray(x)",
            "fingerprint" => "UPDATE product_schema SET fingerprint='drift'",
            "missing" => "DELETE FROM product_schema",
            _ => "PRAGMA user_version=99",
        };
        connection.execute_batch(damage_sql).unwrap();
        drop(connection);
        let Err(error) = SubagentsDatabase::open(&database) else {
            panic!("a damaged file must be refused");
        };
        (error.kind(), error.message().to_owned())
    };
    let unavailable = super::OpenErrorKind::Unavailable;
    assert_eq!(
        refusal("unversioned"),
        (
            unavailable,
            "unversioned product store contains unrecognized state; archive product.sqlite3 and runtime.sqlite3 together, then retry".to_owned()
        )
    );
    assert_eq!(
        refusal("shape"),
        (
            unavailable,
            format!(
                "product store schema shape does not match its exact revision (expected fingerprint {base}); current-schema product state is not authoritative"
            )
        )
    );
    assert_eq!(
        refusal("fingerprint"),
        (
            unavailable,
            format!(
                "product store schema fingerprint does not match its exact revision (expected fingerprint {base}); current-schema product state is not authoritative"
            )
        )
    );
    assert_eq!(
        refusal("missing"),
        (
            unavailable,
            format!(
                "product store schema fingerprint is missing (expected fingerprint {base}); current-schema product state is not authoritative"
            )
        )
    );
    assert_eq!(
        refusal("version"),
        (
            super::OpenErrorKind::UnsupportedPersistence,
            format!(
                "product schema 99, expected {SCHEMA_VERSION}: this product.sqlite3 was created by an incompatible plakd build; move it aside to start fresh"
            )
        )
    );
}

/// A file at any other version is refused as unsupported, never migrated.
#[test]
fn a_foreign_schema_version_is_refused_as_unsupported() {
    // Earlier cohorts have no lineage rows or custody record.
    for foreign in [4_i64, 5, 6, 7, 8, 9, 10, 99] {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("product.sqlite3");
        drop(SubagentsDatabase::open(&database).unwrap());
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .pragma_update(None, "user_version", foreign)
            .unwrap();
        drop(connection);
        let Err(error) = SubagentsDatabase::open(&database) else {
            panic!("a foreign cohort must be refused");
        };
        assert_eq!(error.kind(), super::OpenErrorKind::UnsupportedPersistence);
        assert!(
            error.message().contains(&format!(
                "product schema {foreign}, expected {SCHEMA_VERSION}"
            )),
            "{error}"
        );
    }
}
