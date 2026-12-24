//! Internal implementation shared by the executable, repository tools, and tests.
//! This crate has no supported external Rust API.

pub mod catalog;
#[doc(hidden)]
pub mod catalog_refresh;
pub mod catalog_state;
pub mod config;
pub mod deployment;
pub mod direct_swap;
pub mod mcp_wire;
pub mod network;
pub mod payment;
pub(crate) mod pricing;
pub mod provider_status;
pub mod providers;
pub mod qualification;
mod relevance;
pub mod rotation;
pub mod server;
pub mod shutdown;
pub mod treasury;
pub mod wallet_cli;

#[cfg(test)]
#[path = "../tests/support/h2_capture.rs"]
mod test_h2_capture;
#[cfg(test)]
#[path = "../tests/support/socks.rs"]
mod test_socks;
#[cfg(test)]
#[path = "../tests/support/tls.rs"]
mod test_tls;

pub mod discovery;

#[cfg(test)]
#[path = "../tests/support/signatures.rs"]
mod test_signatures;

pub mod limits;

pub mod output;

pub mod supervision;

pub mod build_identity;

pub mod cover;

mod http_cache;

pub mod discovery_relay;

#[cfg(test)]
#[path = "../tests/support/funding_quote.rs"]
mod test_funding_quote;

#[cfg(test)]
#[path = "../tests/support/log_capture.rs"]
mod test_log_capture;

#[cfg(test)]
#[path = "../tests/support/ports.rs"]
pub(crate) mod test_ports;

pub mod private_fs;
mod strict_json;

/// TOML diagnostics can quote a whole source line or a rejected value.
/// Preserve the usual CLI cause chain only when it has no TOML parser error.
pub fn terminal_error(error: &anyhow::Error) -> String {
    let Some(parse) = error
        .chain()
        .find_map(|e| e.downcast_ref::<toml::de::Error>())
    else {
        return format!("{error:#}");
    };
    let kind = match parse.message() {
        message if message.starts_with("unknown field") => "unknown field",
        message if message.ends_with("expected a boolean") => "expected a boolean",
        network::INVALID_SOCKS_ENDPOINT => network::INVALID_SOCKS_ENDPOINT,
        _ => "invalid syntax or value",
    };
    match parse.span() {
        Some(span) => format!("TOML {kind} at byte offset {}", span.start),
        None => format!("TOML {kind}"),
    }
}

#[cfg(test)]
#[path = "../tests/support/exact.rs"]
mod exact;

#[cfg(test)]
extern crate self as x402_treazury;

#[cfg(test)]
#[path = "../tests/support/credit_observation.rs"]
mod credit_observation;

#[cfg(test)]
#[path = "../tests/support/rpc_evidence.rs"]
mod rpc_evidence;

#[test]
fn misspelled_child_selector_fails_even_on_successful_exit() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "missing::child_fixture"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(std::panic::catch_unwind(|| exact::assert_passed(&output)).is_err());
}
