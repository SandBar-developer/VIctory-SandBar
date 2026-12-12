//! The seeded spread the parser fuzz tests walk with: one generator, so the four tests that use one
//! cannot drift apart in how they mutate.
//!
//! xorshift64* with a fixed seed and no clock, because the crate has no dependencies and a failure
//! has to name its own input. `below` is the only thing the tests need beyond `next`, and it is
//! written to be safe at zero (a caller may ask for `below(len + 1)` before anything is generated).

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}
