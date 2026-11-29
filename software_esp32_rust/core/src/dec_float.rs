//! Decimal text -> binary float, correctly rounded (to nearest, ties to even) like glibc
//! `strtod` and Rust's `str::parse`. One exact path of integer arithmetic for every input: the
//! parser of `core` brings 17 KB of tables and code into the image, this one about a tenth.
//!
//! The text is `-?digits(.digits)?([eE][+-]?digits)?` of at most [`TEXT_MAX`] bytes; the callers
//! check their own, stricter grammar first.

use core::cmp::Ordering;

/// Longest text that is converted.
pub const TEXT_MAX: usize = 40;

/// Words of a [`Big`]: 1280 bits. The largest value on the way is below 2 * 10^363 * 2^3 (1210
/// bits, see [`convert`]).
const WORDS: usize = 40;

/// Unsigned integer of [`WORDS`] 32-bit words, least significant first.
#[derive(Clone, Copy)]
struct Big([u32; WORDS]);

impl Big {
    fn new(v: u32) -> Self {
        let mut b = Big([0; WORDS]);
        if let Some(w) = b.0.first_mut() {
            *w = v;
        }
        b
    }

    /// `self * m + a` (the caller keeps the result inside the words).
    fn mul_add(&mut self, m: u32, a: u32) {
        let mut carry = u64::from(a);
        for w in &mut self.0 {
            let v = u64::from(*w) * u64::from(m) + carry;
            *w = (v & 0xFFFF_FFFF) as u32;
            carry = v >> 32;
        }
    }

    /// `self * 10^k`.
    fn mul_pow10(&mut self, k: u32) {
        for _ in 0..k / 9 {
            self.mul_add(1_000_000_000, 0);
        }
        self.mul_add(10u32.pow(k % 9), 0);
    }

    /// Bit length: 0 for 0.
    fn bits(&self) -> u32 {
        let mut n = 0;
        for (i, &w) in (0u32..).zip(&self.0) {
            if w != 0 {
                n = i * 32 + 32 - w.leading_zeros();
            }
        }
        n
    }

    /// `self << n` (bits shifted past the top are lost).
    fn shl(&mut self, n: u32) {
        let (ws, bs) = ((n / 32) as usize, n % 32);
        let src = self.0;
        let word = |j: Option<usize>| u64::from(j.and_then(|j| src.get(j)).copied().unwrap_or(0));
        for (i, w) in self.0.iter_mut().enumerate() {
            let pair = (word(i.checked_sub(ws)) << 32) + word(i.checked_sub(ws + 1));
            *w = (((pair << bs) >> 32) & 0xFFFF_FFFF) as u32;
        }
    }

    fn ge(&self, o: &Big) -> bool {
        self.0.iter().rev().cmp(o.0.iter().rev()) != Ordering::Less
    }

    /// `self - o` for `self >= o`.
    fn sub(&mut self, o: &Big) {
        let mut borrow = false;
        for (a, &b) in self.0.iter_mut().zip(&o.0) {
            let (v, b1) = a.overflowing_sub(b);
            let (v, b2) = v.overflowing_sub(u32::from(borrow));
            *a = v;
            borrow = b1 || b2;
        }
    }

    fn is_zero(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }
}

/// The parts of a decimal text: the value is `digits * 10^exp10`.
struct Decimal {
    neg: bool,
    /// The digits of the text without its leading zeros, as an integer.
    digits: Big,
    /// How many digits `digits` has: 0 for a value of zero.
    count: i32,
    exp10: i32,
}

/// One run of 1+ ASCII digits at the start of `s`: the run and what follows it.
fn digit_run(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    if n == 0 {
        return None;
    }
    s.split_at_checked(n)
}

fn scan(s: &[u8]) -> Option<Decimal> {
    let (neg, rest) = match s.split_first() {
        Some((b'-', r)) => (true, r),
        _ => (false, s),
    };
    let mut d = Decimal {
        neg,
        digits: Big::new(0),
        count: 0,
        exp10: 0,
    };
    let push = |d: &mut Decimal, run: &[u8]| {
        for &c in run {
            if d.count > 0 || c != b'0' {
                d.digits.mul_add(10, u32::from(c - b'0'));
                d.count += 1;
            }
        }
    };
    let (int, mut rest) = digit_run(rest)?;
    push(&mut d, int);
    if let Some((b'.', r)) = rest.split_first() {
        let (frac, r) = digit_run(r)?;
        push(&mut d, frac);
        // at most TEXT_MAX digits
        d.exp10 = -i32::try_from(frac.len()).ok()?;
        rest = r;
    }
    if let Some((b'e' | b'E', r)) = rest.split_first() {
        let (minus, r) = match r.split_first() {
            Some((b'-', r)) => (true, r),
            Some((b'+', r)) => (false, r),
            _ => (false, r),
        };
        let (run, r) = digit_run(r)?;
        let e = run.iter().fold(0i32, |e, &c| {
            e.saturating_mul(10).saturating_add(i32::from(c - b'0'))
        });
        d.exp10 = d.exp10.saturating_add(if minus { -e } else { e });
        rest = r;
    }
    rest.is_empty().then_some(d)
}

/// The sign and the bits of the float nearest to the text, without its sign bit: `p` bits of
/// precision, largest binary exponent `emax` (53 and 1023 for a double, 24 and 127 for a
/// single).
fn convert(s: &[u8], p: u32, emax: i32) -> Option<(bool, u64)> {
    if s.len() > TEXT_MAX {
        return None;
    }
    let d = scan(s)?;
    let infinity = ((2 * emax + 1) as u64) << (p - 1);
    if d.count == 0 {
        return Some((d.neg, 0));
    }
    // the value lies in [10^(magnitude - 1), 10^magnitude): at least 1e309 is infinite and less
    // than 1e-324 is nothing for a double, the widest format
    let magnitude = d.count.saturating_add(d.exp10);
    if magnitude > 309 {
        return Some((d.neg, infinity));
    }
    if magnitude < -323 {
        return Some((d.neg, 0));
    }
    // value = num / den, exactly: num below 10^309, den at most 10^363
    let (mut num, mut den) = (d.digits, Big::new(1));
    if d.exp10 >= 0 {
        num.mul_pow10(d.exp10.unsigned_abs());
    } else {
        den.mul_pow10(d.exp10.unsigned_abs());
    }
    // equal bit lengths put num / den into (1/2, 2), then into [1, 2): value = that * 2^e2
    let mut e2 = num.bits() as i32 - den.bits() as i32;
    if e2 >= 0 {
        den.shl(e2.unsigned_abs());
    } else {
        num.shl(e2.unsigned_abs());
    }
    if !num.ge(&den) {
        num.shl(1);
        e2 -= 1;
    }
    // 64 bits of the quotient, the first one set; `sticky`: bits beyond them are not all 0
    let mut q = 0u64;
    for _ in 0..64 {
        q <<= 1;
        if num.ge(&den) {
            num.sub(&den);
            q |= 1;
        }
        num.shl(1);
    }
    let sticky = !num.is_zero();
    // bits that stay: p of a normal number, fewer below the smallest normal exponent
    let emin = 1 - emax;
    let keep = p as i32 - (emin - e2).max(0);
    if keep < 0 {
        return Some((d.neg, 0));
    }
    let drop = 64 - keep.unsigned_abs();
    let (m, rem) = if drop == 64 {
        (0, q)
    } else {
        (q >> drop, q & ((1 << drop) - 1))
    };
    let half = 1u64 << (drop - 1);
    let up = rem > half || (rem == half && (sticky || m & 1 == 1));
    // the leading bit of a normal m counts the exponent field up by one, a carry out of m by two
    let bits = (((e2 - emin).max(0) as u64) << (p - 1)) + m + u64::from(up);
    Some((d.neg, bits.min(infinity)))
}

/// The double nearest to the decimal text `s`; None when `s` is not such a text or longer than
/// [`TEXT_MAX`]. A value past the largest double is an infinity, "-0" is -0.0.
pub fn parse_f64(s: &[u8]) -> Option<f64> {
    let (neg, bits) = convert(s, 53, 1023)?;
    Some(f64::from_bits((u64::from(neg) << 63) + bits))
}

/// The single nearest to the decimal text `s` (rounded once, from the exact value); otherwise
/// as [`parse_f64`].
pub fn parse_f32(s: &[u8]) -> Option<f32> {
    let (neg, bits) = convert(s, 24, 127)?;
    Some(f32::from_bits(
        (u32::from(neg) << 31) + u32::try_from(bits).ok()?,
    ))
}

#[cfg(test)]
mod tests;
