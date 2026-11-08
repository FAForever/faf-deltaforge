//! faf-deltaforge: measurement test field and working prototype for the next-generation FAF patching
//! system. `DESIGN-NEXT.md` has the design and the numbers, `ARCHITECTURE.md` the architecture
//! (components, repository format, trust model, invariants); this is the map of the code.
//!
//! ```text
//!   legacy ── inputs: FAF history (CSV + zips + exe builds), retail inventories, mount rule
//!     │
//!     ├── publish ── server: versions -> channel manifests + blobs (+ compliance gate, signed index,
//!     │              retention, push, gc)
//!     │                 │ writes
//!     │               repo ── format (manifest), sign (Ed25519 index), transport (dir/HTTP/S3)
//!     │                 │ reads
//!     ├── client ─── install: signed manifest -> resolver (cheapest recipe chain) -> store -> tree
//!     ├── verify ─── installed tree vs reference straight from the legacy zips
//!     └── analysis ─ measurement commands (phases 1-3), not needed for publish/install
//!
//!   config ─── persisted client settings (flag > env > config file > default)
//!   shared: util (hashes, paths, atomic writes), codec (zstd / bsdiff), leak (retail window index)
//! ```
//!
//! Hard rule: never distribute retail content. Publish only writes patches against content the client
//! already has; the gate in [`publish::gate`] measures what a patch would carry.
//!
//! Tests: unit tests live next to the code; `tests/` runs publish -> install -> verify end to end on a
//! synthetic game (no retail content needed). `scripts/e2e-real.sh` does the same on the real inputs.
// the analyses use ad-hoc tuple types and long parameter lists on purpose
#![allow(clippy::type_complexity, clippy::too_many_arguments)]
pub mod analysis;
pub mod client;
pub mod codec;
pub mod config;
pub mod leak;
pub mod legacy;
pub mod publish;
pub mod repo;
pub mod util;
pub mod verify;
