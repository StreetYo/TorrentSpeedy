//! Ядро TorrentSpeedy: соединяет торрент-клиенты друзей, даже если оба за NAT.

pub mod client;
pub mod deploy;
pub mod engine;
pub mod i18n;
pub mod loader;
pub mod log;
pub mod net;
#[cfg(windows)]
mod process;
pub mod relay;
pub mod setup;
pub mod state;
pub mod stats;
pub mod utorrent;
