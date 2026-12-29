//! How hosts and people talk to the board: the HTTP server, the control connection, and the serial
//! console. What they say is parsed and rendered in `irdra_core::api` and `irdra_core::jobs`.

pub mod console;
pub mod control;
pub mod http;
