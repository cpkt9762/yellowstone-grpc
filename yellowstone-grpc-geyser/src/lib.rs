pub mod auth;
pub mod billing;
pub mod block_reconstruction;
pub mod cache_ext;
pub mod config;
pub mod contact_info;
pub mod file_watcher;
pub mod geyser;
pub mod geyser_subscriber;
pub mod grpc;
pub mod history_protocol;
pub mod history_session;
pub mod metered;
pub mod metrics;
pub mod order_integrity;
pub mod order_protocol;
pub mod order_stream;
pub mod plugin;
pub mod publication;
pub mod ratelimit;
pub mod stream;
pub mod tracked_history;
pub mod util;
pub mod version;
pub use agave_geyser_plugin_interface as plugin_interface;
pub mod bank_thread;
pub mod reverse_index;

pub fn get_thread_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};

    static ATOMIC_ID: AtomicU64 = AtomicU64::new(0);
    let id = ATOMIC_ID.fetch_add(1, Ordering::Relaxed);
    format!("solGeyserGrpc{id:02}")
}

#[cfg(test)]
mod history_vectors;
