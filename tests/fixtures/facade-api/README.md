# Facade API snapshots

The Linux contracts gate compares `cargo-public-api` listings for the empty
facade, OpenAI alone, the native `full` feature union, and the wasm Worker's
feature set. The Mac batch compares the same wasm profile, not the Linux
native profiles.

Each listing includes the whole public API of the facade and of every
first-party library in that profile's normal dependency closure, including
doc-hidden public items. A definition-crate section pins methods and
signatures that rustdoc represents as bare re-exports in the facade section.
The listings omit blanket implementations. Snapshotting a dependency does
not make it a supported direct embedder dependency.

Install the pinned verifier with `just dev-tools install-public-api`. For an
intentional surface change, run `just regenerate public-api`, review the diff,
and commit it with the change. Do not edit the generated listings by hand.
