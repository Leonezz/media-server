pub mod config;
pub mod errors;
pub mod h3;
pub mod node;
pub mod routes;
pub mod server;
pub mod sessions;

// Both synthetic frame kinds carry the two bytes declared for partition 0.
#[cfg(test)]
fn vp8_sample(key: bool, (width, height): (u32, u32)) -> axum::body::Bytes {
    use axum::body::Bytes;

    if !key {
        return Bytes::from_static(&[0x51, 0, 0, 0x55, 0x66]);
    }
    let [w0, w1] = u16::try_from(width).unwrap().to_le_bytes();
    let [h0, h1] = u16::try_from(height).unwrap().to_le_bytes();
    Bytes::copy_from_slice(&[0x50, 0, 0, 0x9d, 1, 0x2a, w0, w1, h0, h1, 0, 0])
}
