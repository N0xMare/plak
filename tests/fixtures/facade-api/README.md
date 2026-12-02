# Facade API snapshots

The native contracts gate compares these `cargo-public-api` listings to the
current documented `plakous` interface. The profiles cover the empty facade,
OpenAI alone, the native `full` feature union, and the wasm Worker's feature
set. The records omit compiler blanket implementations and document-hidden
items. For re-exports from other crates, rustdoc JSON records the export
name; the external compile contracts also exercise their methods.

Install the pinned verifier with `just dev-tools install-public-api`. For an
intentional surface change, run `just regenerate public-api`, review the diff,
and commit it with the change. Do not edit the generated listings by hand.
