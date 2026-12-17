//! Freeport's engine: route discovery, the WARP tunnel and the local SOCKS
//! proxy, shared by the CLI and nothing else. One transport (MASQUE H2), one
//! job: connect and serve.

pub mod engine;
pub mod model;
pub mod net;
pub mod settings;
