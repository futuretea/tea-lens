use interprocess::local_socket;
pub fn bad() {
    let _ = core::any::type_name_of_val(&local_socket::GenericFilePath);
}
