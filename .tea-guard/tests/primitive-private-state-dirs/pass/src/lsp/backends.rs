pub fn ensure_secure_state_dir() {
    let _ = std::fs::create_dir_all("/tmp/x");
}
