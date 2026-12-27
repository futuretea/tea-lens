pub fn bypass() {
    let _ = std::fs::canonicalize(".");
}
