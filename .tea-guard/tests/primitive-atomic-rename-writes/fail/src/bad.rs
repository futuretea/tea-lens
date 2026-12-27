pub fn bypass() {
    let _ = std::fs::rename("a", "b");
}
