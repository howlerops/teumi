//! teumi-router — model selection.
//!
//! LEDGER items: R1 (heuristic `ModelSelector`: conservative tier mapping,
//! always-populated `reason`), R2 (embedded model catalog with context
//! windows + $/1M pricing + tier, plus lookup and pricing math).
//! Phase 3a adds the learned router (hashing-vectorizer + centroids) and
//! the eval harness; the Jev adapter lands when its API is documented.
//!
//! - [`catalog`] — R2: static model data, `lookup`, cost math.
//! - [`live`]: rows for models a provider lists and the catalog does not.
//! - [`names`]: retired and short model names.
//! - [`selector`] — R1: `HeuristicSelector` implementing
//!   `teumi_core::ModelSelector`.
//!
//! Prices are approximate, see the catalog module docs.

pub mod auto_tiers;
pub mod catalog;
pub mod learned;
pub mod live;
pub mod lookup;
pub mod names;
pub mod pair;
pub mod selector;

pub use auto_tiers::{derive_tier_candidates, derive_tiers, TierCandidates};
pub use catalog::{
    all, catalog, default_model, lookup, serves, set_live, set_serving, ModelInfo, Tier,
};
pub use selector::HeuristicSelector;
