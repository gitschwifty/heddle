//! Provider abstraction (LLM HTTP clients).

pub mod factory;
pub mod observation;
pub mod openrouter;
pub mod overrides;
pub mod settings;
pub mod types;

pub use factory::{create_providers, Providers};
pub use openrouter::{create_openrouter_provider, create_straitly_provider};
pub use types::{Provider, ProviderConfig, RetryConfig};
