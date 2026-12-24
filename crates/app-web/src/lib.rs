use sr2_protocol::PlatformConfig;
use wasm_bindgen::prelude::*;

/// Smoke-test entrypoint exported to JS/Vite (Phase 0.1.3).
#[wasm_bindgen]
pub fn run_smoke_check(ticks: u32) -> String {
    let status = sr2_client_bevy::run_smoke_check("wasm32-web", ticks);
    serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string())
}

/// Starts the Bevy application bound to the target HTML `<canvas>` selector.
#[wasm_bindgen]
pub fn start_web_app(canvas_selector: String) {
    let config = PlatformConfig {
        title: "SR2 Clone (Web)".to_string(),
        canvas_selector: Some(canvas_selector),
    };
    sr2_client_bevy::build_app(config).run();
}
