fn main() {
    // ElementHandle tests look up ids such as MainWindow::process_row_hit_target.
    // Debug builds emit that info so `cargo test` matches CI without a separate
    // variable. Release builds stay quiet unless SLINT_EMIT_DEBUG_INFO is set.
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let emit_debug_info = profile == "debug" || std::env::var_os("SLINT_EMIT_DEBUG_INFO").is_some();
    let config = slint_build::CompilerConfiguration::new().with_debug_info(emit_debug_info);
    slint_build::compile_with_config("ui/main.slint", config).expect("the desktop UI must compile");
}
