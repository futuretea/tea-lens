pub fn bad_dir() {
    let _ = std::fs::create_dir_all("/tmp/x");
}
