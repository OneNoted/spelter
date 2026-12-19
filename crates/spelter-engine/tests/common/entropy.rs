use std::sync::atomic::{AtomicU64, Ordering};

pub fn counter(start: u64) -> impl Fn(&mut [u8]) -> spelter_core::Result<()> {
    let counter = AtomicU64::new(start);
    move |bytes| {
        for chunk in bytes.chunks_mut(8) {
            let mut mixed = counter
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15);
            mixed ^= mixed >> 30;
            mixed = mixed.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            mixed ^= mixed >> 27;
            for (byte, value) in chunk.iter_mut().zip(mixed.to_be_bytes()) {
                *byte = value;
            }
        }
        Ok(())
    }
}
