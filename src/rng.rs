use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};

static SEED_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct Xoshiro256StarStar {
    s0: u64,
    s1: u64,
    s2: u64,
    s3: u64,
}

impl Xoshiro256StarStar {
    fn from_entropy() -> Self {
        let mut seed = entropy_word();
        let s0 = splitmix64(&mut seed);
        seed ^= entropy_word();
        let s1 = splitmix64(&mut seed);
        seed ^= entropy_word();
        let s2 = splitmix64(&mut seed);
        seed ^= entropy_word();
        let s3 = splitmix64(&mut seed);
        let s0 = if (s0 | s1 | s2 | s3) == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            s0
        };
        Self { s0, s1, s2, s3 }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.s1.wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s1 << 17;

        self.s2 ^= self.s0;
        self.s3 ^= self.s1;
        self.s1 ^= self.s2;
        self.s0 ^= self.s3;
        self.s2 ^= t;
        self.s3 = self.s3.rotate_left(45);

        result
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn entropy_word() -> u64 {
    RandomState::new().hash_one(SEED_COUNTER.fetch_add(1, Ordering::Relaxed))
}

thread_local! {
    static THREAD_RNG: Cell<Xoshiro256StarStar> = Cell::new(Xoshiro256StarStar::from_entropy());
}

fn next_u64() -> u64 {
    THREAD_RNG.with(|cell| {
        let mut rng = cell.get();
        let value = rng.next_u64();
        cell.set(rng);
        value
    })
}

pub fn random_f64() -> f64 {
    const SCALE: f64 = 1.0 / ((1_u64 << 53) as f64);
    ((next_u64() >> 11) as f64) * SCALE
}

pub fn random_index(bound: usize) -> usize {
    if bound <= 1 {
        return 0;
    }
    let bound = bound as u64;
    let threshold = bound.wrapping_neg() % bound;
    loop {
        let value = next_u64();
        if value >= threshold {
            return (value % bound) as usize;
        }
    }
}

pub fn uuid_v4() -> String {
    let hi = next_u64();
    let lo = next_u64();

    let p1 = (hi >> 32) as u32;
    let p2 = ((hi >> 16) & 0xffff) as u16;
    let p3 = ((hi & 0x0fff) | 0x4000) as u16;
    let p4 = (((lo >> 48) & 0x3fff) | 0x8000) as u16;
    let p5 = lo & 0x0000_ffff_ffff_ffff;

    format!("{p1:08x}-{p2:04x}-{p3:04x}-{p4:04x}-{p5:012x}")
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn random_f64_is_in_unit_interval_and_varies() {
        let mut seen = HashSet::new();
        for _ in 0..128 {
            let v = random_f64();
            assert!((0.0..1.0).contains(&v), "out of range: {v}");
            seen.insert(v.to_bits());
        }
        assert!(seen.len() > 100);
    }

    #[test]
    fn random_index_respects_bounds_and_covers_range() {
        assert_eq!(random_index(0), 0);
        assert_eq!(random_index(1), 0);

        let mut seen = HashSet::new();
        for _ in 0..256 {
            let idx = random_index(5);
            assert!(idx < 5, "out of range: {idx}");
            seen.insert(idx);
        }
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn uuid_v4_matches_rfc_format_and_is_unique() {
        let mut seen = HashSet::new();
        for _ in 0..128 {
            let id = uuid_v4();
            assert_eq!(id.len(), 36);
            let bytes = id.as_bytes();
            assert_eq!(bytes[8], b'-');
            assert_eq!(bytes[13], b'-');
            assert_eq!(bytes[14], b'4');
            assert_eq!(bytes[18], b'-');
            assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
            assert_eq!(bytes[23], b'-');
            for (i, &b) in bytes.iter().enumerate() {
                if !matches!(i, 8 | 13 | 18 | 23) {
                    assert!(
                        b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
                        "invalid hex byte {b} at {i} in {id}"
                    );
                }
            }
            assert!(seen.insert(id), "duplicate uuid generated");
        }
    }
}
