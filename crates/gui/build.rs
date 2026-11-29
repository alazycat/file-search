// Embed the application icon into the Windows executable resource. GPUI on
// Windows takes the window/taskbar icon from the exe's resources; there is no
// runtime API for it (unlike the previous egui/eframe `ViewportBuilder::icon`).
fn main() {
    #[cfg(target_os = "windows")]
    {
        let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.ico");
        if icon.exists() {
            winresource::WindowsResource::new()
                .set_icon(icon.to_str().expect("icon path is valid UTF-8"))
                .compile()
                .expect("failed to compile Windows resources");
        }
    }
}
