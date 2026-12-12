pub mod assets;
pub mod config;
pub mod runtime;

pub use assets::Asset;
pub use config::EmbedConfig;
pub use hud_core;
pub use runtime::{EmbedRuntime, EmitFn, EVENT_ROUTE_UPDATE, EVENT_VISIBILITY};

pub const PROTOCOL_SCHEME: &str = "magpie-hud";
