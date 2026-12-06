fn main() {
    let _ = ring::digest::digest(&ring::digest::SHA256, b"x");
    let _ = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b"x");
    let _ = zstd::encode_all(&b"x"[..], 3);
    let _ = rusqlite::Connection::open_in_memory();
    let _ = git2::Version::get();
}
