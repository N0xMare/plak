//! Projects Home stores (schema revision 7): a repository and its main
//! folder on each machine.

/// The tables schema revision 7 adds. `home_project` keeps each project's
/// document, one per repository; `home_session_folder` the main folder of a
/// session's checkout, as its runner reported it, and the project it is
/// being cloned for until the clone is there.
pub(super) const V7_SCHEMA: &[(&str, &str)] = &[
    (
        "home_project",
        "CREATE TABLE home_project(id TEXT PRIMARY KEY, repository TEXT NOT NULL UNIQUE,
         document TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_session_folder",
        "CREATE TABLE home_session_folder(tree TEXT PRIMARY KEY, main TEXT NOT NULL,
         cloning TEXT) WITHOUT ROWID",
    ),
];
