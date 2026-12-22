// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Compact pure-Rust ISO/IEC 18004 QR Code encoder (Byte mode, ECC Level L, Versions 1..=8).
//! Zero external crates — renders real scannable pairing QR matrices directly onto Wayland `wl_shm`.

#[derive(Clone, Debug)]
pub struct QrMatrix {
    pub size: usize,
    modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

struct VersionSpec {
    version: usize,
    size: usize,
    blocks: usize,
    data_per_block: usize,
    ec_per_block: usize,
    align: &'static [usize],
}

// ISO/IEC 18004 ECC Level L specs for Versions 1..=8 (up to 192 UTF-8 bytes).
const SPECS: &[VersionSpec] = &[
    VersionSpec { version: 1, size: 21, blocks: 1, data_per_block: 19, ec_per_block: 7, align: &[] },
    VersionSpec { version: 2, size: 25, blocks: 1, data_per_block: 34, ec_per_block: 10, align: &[6, 18] },
    VersionSpec { version: 3, size: 29, blocks: 1, data_per_block: 55, ec_per_block: 15, align: &[6, 22] },
    VersionSpec { version: 4, size: 33, blocks: 1, data_per_block: 80, ec_per_block: 20, align: &[6, 26] },
    VersionSpec { version: 5, size: 37, blocks: 1, data_per_block: 108, ec_per_block: 26, align: &[6, 30] },
    VersionSpec { version: 6, size: 41, blocks: 2, data_per_block: 68, ec_per_block: 18, align: &[6, 34] },
    VersionSpec { version: 7, size: 45, blocks: 2, data_per_block: 78, ec_per_block: 20, align: &[6, 22, 38] },
    VersionSpec { version: 8, size: 49, blocks: 2, data_per_block: 97, ec_per_block: 24, align: &[6, 24, 42] },
];

fn gf_mul(mut x: u8, mut y: u8) -> u8 {
    let mut z = 0u8;
    for _ in 0..8 {
        if (y & 1) != 0 {
            z ^= x;
        }
        let carry = (x & 0x80) != 0;
        x <<= 1;
        if carry {
            x ^= 0x1D; // primitive poly 0x11D
        }
        y >>= 1;
    }
    z
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], poly_gen: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; poly_gen.len()];
    for &b in data {
        let factor = b ^ rem[0];
        rem.rotate_left(1);
        *rem.last_mut().unwrap() = 0;
        for (r, &g) in rem.iter_mut().zip(poly_gen.iter()) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

pub fn format_bits_l(mask: u8) -> u16 {
    // ECC-L = 0b01
    let data = (0b01u16 << 3) | u16::from(mask & 7);
    let mut rem = data << 10;
    for i in (0..5).rev() {
        if ((rem >> (i + 10)) & 1) != 0 {
            rem ^= 0x537 << i;
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

pub fn version_bits(version: usize) -> u32 {
    let mut rem = (version as u32) << 12;
    for i in (0..6).rev() {
        if ((rem >> (i + 12)) & 1) != 0 {
            rem ^= 0x1F25 << i;
        }
    }
    ((version as u32) << 12) | rem
}

fn build_codewords(payload: &[u8], spec: &VersionSpec) -> Vec<u8> {
    let total_data = spec.blocks * spec.data_per_block;
    let mut bits = Vec::with_capacity(total_data * 8);
    let push_bits = |v: &mut Vec<bool>, val: u32, count: usize| {
        for i in (0..count).rev() {
            v.push(((val >> i) & 1) != 0);
        }
    };
    // Byte mode indicator = 0100, 8-bit character count (valid for Versions 1..=9).
    push_bits(&mut bits, 0b0100, 4);
    push_bits(&mut bits, payload.len() as u32, 8);
    for &b in payload {
        push_bits(&mut bits, u32::from(b), 8);
    }
    let cap_bits = total_data * 8;
    let term = (cap_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut data = Vec::with_capacity(total_data);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        data.push(byte);
    }
    let mut pad_idx = 0usize;
    while data.len() < total_data {
        data.push(if pad_idx.is_multiple_of(2) { 0xEC } else { 0x11 });
        pad_idx += 1;
    }

    let poly_gen = rs_generator(spec.ec_per_block);
    let mut data_blocks = Vec::with_capacity(spec.blocks);
    let mut ec_blocks = Vec::with_capacity(spec.blocks);
    for b in 0..spec.blocks {
        let slice = &data[b * spec.data_per_block..(b + 1) * spec.data_per_block];
        data_blocks.push(slice);
        ec_blocks.push(rs_remainder(slice, &poly_gen));
    }

    let mut out = Vec::with_capacity(spec.blocks * (spec.data_per_block + spec.ec_per_block));
    for i in 0..spec.data_per_block {
        for blk in &data_blocks {
            out.push(blk[i]);
        }
    }
    for i in 0..spec.ec_per_block {
        for blk in &ec_blocks {
            out.push(blk[i]);
        }
    }
    out
}

fn mask_bit(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => ((y / 2) + (x / 3)).is_multiple_of(2),
        5 => ((x * y) % 2 + (x * y) % 3) == 0,
        6 => ((x * y) % 2 + (x * y) % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + (x * y) % 3).is_multiple_of(2),
    }
}

fn place_finder(mods: &mut [bool], func: &mut [bool], size: usize, cx: isize, cy: isize) {
    for dy in -4..=4isize {
        for dx in -4..=4isize {
            let x = cx + dx;
            let y = cy + dy;
            if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
                let d = dx.abs().max(dy.abs());
                let idx = (y as usize) * size + (x as usize);
                mods[idx] = d != 2 && d != 4;
                func[idx] = true;
            }
        }
    }
}

fn place_alignment(mods: &mut [bool], func: &mut [bool], size: usize, cx: usize, cy: usize) {
    for dy in -2..=2isize {
        for dx in -2..=2isize {
            let x = (cx as isize + dx) as usize;
            let y = (cy as isize + dy) as usize;
            let d = dx.abs().max(dy.abs());
            let idx = y * size + x;
            mods[idx] = d != 1;
            func[idx] = true;
        }
    }
}

fn write_format(mods: &mut [bool], func: &mut [bool], size: usize, bits: u16) {
    let set = |m: &mut [bool], f: &mut [bool], x: usize, y: usize, dark: bool| {
        let idx = y * size + x;
        m[idx] = dark;
        f[idx] = true;
    };
    for i in 0..6 {
        set(mods, func, 8, i, ((bits >> i) & 1) != 0);
    }
    set(mods, func, 8, 7, ((bits >> 6) & 1) != 0);
    set(mods, func, 8, 8, ((bits >> 7) & 1) != 0);
    set(mods, func, 7, 8, ((bits >> 8) & 1) != 0);
    for i in 9..15 {
        set(mods, func, 14 - i, 8, ((bits >> i) & 1) != 0);
    }
    for i in 0..8 {
        set(mods, func, size - 1 - i, 8, ((bits >> i) & 1) != 0);
    }
    for i in 8..15 {
        set(mods, func, 8, size - 15 + i, ((bits >> i) & 1) != 0);
    }
    set(mods, func, 8, size - 8, true); // dark module
}

fn write_version(mods: &mut [bool], func: &mut [bool], size: usize, version: usize) {
    if version < 7 {
        return;
    }
    let bits = version_bits(version);
    for i in 0..18 {
        let dark = ((bits >> i) & 1) != 0;
        let a = size - 11 + (i % 3);
        let b = i / 3;
        mods[b * size + a] = dark;
        func[b * size + a] = true;
        mods[a * size + b] = dark;
        func[a * size + b] = true;
    }
}

fn penalty_score(mods: &[bool], size: usize) -> usize {
    let mut score = 0usize;
    // Rule 1: adjacent runs in rows & cols
    for y in 0..size {
        let mut run = 1usize;
        for x in 1..size {
            if mods[y * size + x] == mods[y * size + x - 1] {
                run += 1;
            } else {
                if run >= 5 {
                    score += run - 2;
                }
                run = 1;
            }
        }
        if run >= 5 {
            score += run - 2;
        }
    }
    for x in 0..size {
        let mut run = 1usize;
        for y in 1..size {
            if mods[y * size + x] == mods[(y - 1) * size + x] {
                run += 1;
            } else {
                if run >= 5 {
                    score += run - 2;
                }
                run = 1;
            }
        }
        if run >= 5 {
            score += run - 2;
        }
    }
    // Rule 2: 2x2 uniform blocks
    for y in 0..size - 1 {
        for x in 0..size - 1 {
            let c = mods[y * size + x];
            if c == mods[y * size + x + 1]
                && c == mods[(y + 1) * size + x]
                && c == mods[(y + 1) * size + x + 1]
            {
                score += 3;
            }
        }
    }
    score
}

/// Encodes UTF-8 text (up to 192 bytes) into a scannable QR Code (ECC Level L).
pub fn encode_text(text: &str) -> Option<QrMatrix> {
    let payload = text.as_bytes();
    if payload.is_empty() {
        return None;
    }
    let spec = SPECS
        .iter()
        .find(|s| payload.len() + 2 <= s.blocks * s.data_per_block)?;
    let size = spec.size;
    let codewords = build_codewords(payload, spec);

    let mut base = vec![false; size * size];
    let mut func = vec![false; size * size];

    // Timing strips
    for i in 0..size {
        let dark = i.is_multiple_of(2);
        base[6 * size + i] = dark;
        func[6 * size + i] = true;
        base[i * size + 6] = dark;
        func[i * size + 6] = true;
    }

    // Finder patterns + separators
    place_finder(&mut base, &mut func, size, 3, 3);
    place_finder(&mut base, &mut func, size, (size - 4) as isize, 3);
    place_finder(&mut base, &mut func, size, 3, (size - 4) as isize);

    // Alignment patterns
    let n_align = spec.align.len();
    for (i, &ay) in spec.align.iter().enumerate() {
        for (j, &ax) in spec.align.iter().enumerate() {
            let skip = (i == 0 && j == 0)
                || (i == 0 && j + 1 == n_align)
                || (i + 1 == n_align && j == 0);
            if !skip {
                place_alignment(&mut base, &mut func, size, ax, ay);
            }
        }
    }

    // Reserve format & version info regions
    write_format(&mut base, &mut func, size, format_bits_l(0));
    write_version(&mut base, &mut func, size, spec.version);

    // Place data + EC bits in standard 2-column upward/downward zigzag
    let mut bit_idx = 0usize;
    let total_bits = codewords.len() * 8;
    let mut right = (size as isize) - 1;
    let mut upward = true;
    while right >= 1 {
        if right == 6 {
            right -= 1; // skip vertical timing column
        }
        for step in 0..size {
            let y = if upward { size - 1 - step } else { step };
            for dx in 0..2isize {
                let x = (right - dx) as usize;
                let idx = y * size + x;
                if !func[idx] {
                    let bit = if bit_idx < total_bits {
                        ((codewords[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1) != 0
                    } else {
                        false
                    };
                    base[idx] = bit;
                    bit_idx += 1;
                }
            }
        }
        right -= 2;
        upward = !upward;
    }

    // Evaluate masks 0..=7 and select the best scannable matrix
    let mut best_mods = base.clone();
    let mut best_score = usize::MAX;
    for mask in 0u8..8 {
        let mut cand = base.clone();
        for y in 0..size {
            for x in 0..size {
                let idx = y * size + x;
                if !func[idx] && mask_bit(mask, x, y) {
                    cand[idx] = !cand[idx];
                }
            }
        }
        let mut tmp_func = func.clone();
        write_format(&mut cand, &mut tmp_func, size, format_bits_l(mask));
        let sc = penalty_score(&cand, size);
        if sc < best_score {
            best_score = sc;
            best_mods = cand;
        }
    }

    Some(QrMatrix {
        size,
        modules: best_mods,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_bch_constants_and_twindesk_pair_url() {
        assert_eq!(format_bits_l(0), 0x77C4);
        assert_eq!(version_bits(7), 0x07C94);
        assert_eq!(version_bits(8), 0x085BC);

        let url = "twindesk://pair?id=621f20e4426e05a61366dad2330a2ad2&n=enigma&a=203.0.113.51&p=47800&k=019ce76fd9bec884";
        let qr = encode_text(url).expect("should encode pairing URL");
        assert!(qr.size >= 37 && qr.size <= 49);
        // Check 3 finder pattern centers & outer borders + dark module
        assert!(qr.get(0, 0) && qr.get(3, 3) && !qr.get(1, 1));
        assert!(qr.get(qr.size - 1, 0) && qr.get(qr.size - 4, 3));
        assert!(qr.get(0, qr.size - 1) && qr.get(3, qr.size - 4));
        assert!(qr.get(8, qr.size - 8));
    }
}
