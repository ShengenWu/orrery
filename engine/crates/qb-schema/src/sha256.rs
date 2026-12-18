//! Incremental SHA-256 as specified by FIPS 180-4.

const INITIAL: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    used: usize,
    bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: INITIAL,
            block: [0; 64],
            used: 0,
            bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.bytes = self.bytes.wrapping_add(data.len() as u64);
        if self.used != 0 {
            let count = (64 - self.used).min(data.len());
            self.block[self.used..self.used + count].copy_from_slice(&data[..count]);
            self.used += count;
            if self.used < 64 {
                return;
            }
            compress(&mut self.state, &self.block);
            data = &data[count..];
        }
        let (blocks, tail) = data.as_chunks::<64>();
        for block in blocks {
            compress(&mut self.state, block);
        }
        self.block[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_length = self.bytes.wrapping_mul(8);
        let padding_len = if self.used < 56 {
            56 - self.used
        } else {
            120 - self.used
        };
        let mut padding = [0; 64];
        padding[0] = 0x80;
        self.update(&padding[..padding_len]);
        self.update(&bit_length.to_be_bytes());

        let mut digest = [0; 32];
        for (bytes, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *bytes = word.to_be_bytes();
        }
        digest
    }

    pub fn finalize_hex(self) -> String {
        use std::fmt::Write;

        let mut hex = String::with_capacity(64);
        for byte in self.finalize() {
            write!(hex, "{byte:02x}").unwrap();
        }
        hex
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize()
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut words = [0u32; 16];
    for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*bytes);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    // Only the previous sixteen message words are needed. Compute each new
    // word just before its round, giving the compiler independent work to schedule.
    macro_rules! scheduled {
        ($i:expr) => {{
            let i = $i;
            let x = words[(i + 1) & 15];
            let y = words[(i + 14) & 15];
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            words[i & 15]
                .wrapping_add(s0)
                .wrapping_add(words[(i + 9) & 15])
                .wrapping_add(s1)
        }};
    }
    macro_rules! expand {
        ($i:expr) => {{
            let next = scheduled!($i);
            words[$i & 15] = next;
            next
        }};
    }
    macro_rules! initial {
        ($i:expr) => {
            words[$i]
        };
    }
    macro_rules! round {
        ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident, $i:expr, $word:ident) => {{
            let message = $word!($i);
            let s1 = $e.rotate_right(6) ^ $e.rotate_right(11) ^ $e.rotate_right(25);
            let choose = $g ^ ($e & ($f ^ $g));
            let t1 = $h
                .wrapping_add(s1)
                .wrapping_add(choose)
                .wrapping_add(K[$i])
                .wrapping_add(message);
            let s0 = $a.rotate_right(2) ^ $a.rotate_right(13) ^ $a.rotate_right(22);
            let majority = ($a & $b) ^ (($a ^ $b) & $c);
            $d = $d.wrapping_add(t1);
            $h = t1.wrapping_add(s0).wrapping_add(majority);
        }};
    }
    // Rotate the names of the working registers. After eight rounds the
    // names match the original order again.
    macro_rules! rounds {
        ($i:expr, $word:ident) => {
            rounds!($i, $word, $word)
        };
        ($i:expr, $word:ident, $last:ident) => {{
            round!(a, b, c, d, e, f, g, h, $i, $word);
            round!(h, a, b, c, d, e, f, g, $i + 1, $word);
            round!(g, h, a, b, c, d, e, f, $i + 2, $word);
            round!(f, g, h, a, b, c, d, e, $i + 3, $word);
            round!(e, f, g, h, a, b, c, d, $i + 4, $word);
            round!(d, e, f, g, h, a, b, c, $i + 5, $word);
            round!(c, d, e, f, g, h, a, b, $i + 6, $last);
            round!(b, c, d, e, f, g, h, a, $i + 7, $last);
        }};
    }

    rounds!(0, initial);
    rounds!(8, initial);
    rounds!(16, expand);
    rounds!(24, expand);
    rounds!(32, expand);
    rounds!(40, expand);
    rounds!(48, expand);
    rounds!(56, expand, scheduled);
    for (word, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress_reference(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut words = [0u32; 64];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..64 {
            let x = words[i - 15];
            let y = words[i - 2];
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            words[i] = words[i - 16]
                .wrapping_add(s0)
                .wrapping_add(words[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (constant, word) in K.into_iter().zip(words) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(choose)
                .wrapping_add(constant)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            [a, b, c, d, e, f, g, h] = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (word, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(value);
        }
    }

    #[test]
    fn optimized_compression_matches_reference_across_blocks() {
        let mut reference = INITIAL;
        let mut optimized = INITIAL;
        let mut seed = 41u32;
        for _ in 0..256 {
            let mut block = [0u8; 64];
            for bytes in block.as_chunks_mut::<4>().0 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *bytes = seed.to_le_bytes();
            }
            compress_reference(&mut reference, &block);
            compress(&mut optimized, &block);
            assert_eq!(reference, optimized);
        }
    }

    #[test]
    fn fips_vectors() {
        let million = vec![b'a'; 1_000_000];
        let vectors: [(&[u8], &str); 5] = [
            (b"", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (b"abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
            (&million, "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"),
        ];
        for (input, expected) in vectors {
            assert_eq!(sha256_hex(input), expected, "input length {}", input.len());
        }
    }

    #[test]
    fn fragmented_updates_match_one_shot() {
        let data: Vec<u8> = (0..1025).map(|i| (i % 251) as u8).collect();
        for size in [1, 3, 55, 56, 63, 64, 65, 128, 129] {
            let mut hash = Sha256::new();
            for chunk in data.chunks(size) {
                hash.update(chunk);
                hash.update(&[]);
            }
            assert_eq!(hash.finalize(), sha256_bytes(&data), "chunk size {size}");
        }
    }
}
