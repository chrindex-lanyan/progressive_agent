#[tokio::main]
async fn main() {
    if pa_webui::run().await.is_err() {
        // Keep credentials and request bodies out of startup diagnostics.
        eprintln!("webui: startup or transport failed");
        std::process::exit(1);
    }
}
