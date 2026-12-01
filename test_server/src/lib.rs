//! Scripted WebSocket servers shared by the simulation and real-FreeSWITCH tests
//! (`docs/testing-plan.md`).

mod server;
mod sink;

pub use server::{Conn, Frame, Pending, Server};
pub use sink::{Sink, Streamer};
