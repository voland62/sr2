#[cfg(not(target_arch = "wasm32"))]
fn main() {
    let bind_addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "0.0.0.0:3536".to_string());

    if let Err(err) = sr2_networking::signaling::run_signaling_server_blocking(&bind_addr) {
        eprintln!("Failed to start SR2 signaling server on {bind_addr}: {err}");
        std::process::exit(1);
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}
