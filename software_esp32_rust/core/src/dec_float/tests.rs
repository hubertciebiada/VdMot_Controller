//! `dec_float` against the parser of the standard library, which rounds correctly: the same
//! bits for every text of the grammar, for a double and for a single.

use std::format;
use std::string::String;

use super::{parse_f32, parse_f64, TEXT_MAX};

/// The bits both parsers give for `s` as a double and as a single.
fn check(s: &str) {
    let want64 = s.parse::<f64>().expect("a number of the standard library");
    let want32 = s.parse::<f32>().expect("a number of the standard library");
    let got64 = parse_f64(s.as_bytes()).unwrap_or_else(|| panic!("{s}: no double"));
    let got32 = parse_f32(s.as_bytes()).unwrap_or_else(|| panic!("{s}: no single"));
    assert_eq!(
        got64.to_bits(),
        want64.to_bits(),
        "{s}: double {got64:e}, the standard library {want64:e}"
    );
    assert_eq!(
        got32.to_bits(),
        want32.to_bits(),
        "{s}: single {got32:e}, the standard library {want32:e}"
    );
}

/// The generator of the C++ tests (`SimLcg`): the same texts on every run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }

    fn digits(&mut self, out: &mut String, n: u64) {
        for _ in 0..n {
            out.push(char::from(b'0' + self.below(10) as u8));
        }
    }
}

#[test]
fn zero_keeps_its_sign_and_needs_no_digit_but_zeros() {
    for s in [
        "0", "-0", "0.0", "-0.000", "0e5", "-0E-5", "000", "0.0e+400", "-0e-400",
    ] {
        check(s);
    }
    assert_eq!(parse_f64(b"-0").map(f64::to_bits), Some(1 << 63));
    assert_eq!(parse_f32(b"-0.0").map(f32::to_bits), Some(1 << 31));
    assert_eq!(parse_f64(b"0").map(f64::to_bits), Some(0));
}

#[test]
fn plain_numbers_of_a_config_and_of_a_command() {
    for s in [
        "1",
        "-1",
        "10",
        "100",
        "0.5",
        "-0.5",
        "0.1",
        "0.2",
        "0.3",
        "1.25",
        "21.5",
        "-12.345678",
        "100.0",
        "99.999",
        "0.000001",
        "123456.789",
        "3.3",
        "2.5",
        "0.05",
        "1e3",
        "1E3",
        "1e+3",
        "1e-3",
        "-2.5e-1",
        "12345678901234567890",
        "0.30000000000000004",
        "4294967296",
        "18446744073709551616",
        "007",
        "1.0e0",
    ] {
        check(s);
    }
}

#[test]
fn a_tie_goes_to_the_even_neighbour_and_one_digit_more_breaks_it() {
    for s in [
        // 2^53 + 1 and its neighbours: halfway between two doubles
        "9007199254740993",
        "9007199254740995",
        "9007199254740993.0000000000000000000001",
        "9007199254740992.9999999999999999999999",
        "9007199254740994.999999999999999",
        "9007199254740995.000000000000001",
        "900719925474099.3e1",
        "90071992547409930e-1",
        // 2^24 + 1 and its neighbours: halfway between two singles
        "16777217",
        "16777219",
        "16777217.000000000000000000001",
        "16777216.999999999999999999999",
        // halfway between two singles, not between two doubles: rounding twice goes wrong
        "1.00000017881393432617187499",
        "1.000000178813934326171875",
        "1.00000017881393432617187501",
        "0.500000029802322387695312500",
        "0.500000029802322387695312501",
    ] {
        check(s);
    }
}

#[test]
fn the_largest_double_and_single_end_in_infinity() {
    for s in [
        "1.7976931348623157e308",
        "1.7976931348623158e308",
        "1.79769313486231580793e308",
        "1.797693134862315807e308",
        "1.7976931348623159e308",
        "1e308",
        "9.99e308",
        "1e309",
        "0.1e310",
        "100e307",
        "179769313486231570000000000000000000e273",
        "-1e309",
        "1e400",
        "-1e5000",
        "1e99999999999999999999999999999999999",
        "3.4028234e38",
        "3.4028235e38",
        "3.40282356e38",
        "3.40282357e38",
        "3.4028236e38",
        "1e39",
    ] {
        check(s);
    }
    assert_eq!(parse_f64(b"1e309"), Some(f64::INFINITY));
    assert_eq!(parse_f64(b"-1e5000"), Some(f64::NEG_INFINITY));
    assert_eq!(parse_f32(b"1e39"), Some(f32::INFINITY));
}

#[test]
fn the_smallest_double_and_single_end_in_zero() {
    for s in [
        "2.2250738585072014e-308",
        "2.2250738585072011e-308",
        "2.2250738585072009e-308",
        "4.9406564584124654e-324",
        "4.9e-324",
        "5e-324",
        "9e-324",
        "7.4e-324",
        "7.5e-324",
        "3e-324",
        "2.4703282292062327e-324",
        "2.4703282292062328e-324",
        "2.5e-324",
        "2e-324",
        "1e-324",
        "0.9e-323",
        "1e-325",
        "0.000000000000000000000000000000001e-290",
        "1e-400",
        "-1e-5000",
        "1e-99999999999999999999999999999999999",
        "1.17549435e-38",
        "1.17549428e-38",
        "1.4e-45",
        "7.1e-46",
        "7.0064923216240854e-46",
        "7.0064923216240853e-46",
        "7e-46",
        "1e-46",
        "1e-60",
    ] {
        check(s);
    }
    assert_eq!(parse_f64(b"-1e-5000").map(f64::to_bits), Some(1 << 63));
    assert_eq!(parse_f64(b"3e-324").map(f64::to_bits), Some(1));
    assert_eq!(parse_f64(b"2e-324").map(f64::to_bits), Some(0));
}

#[test]
fn the_longest_text_is_converted_and_one_byte_more_is_none() {
    let longest = "1234567890123456789012345678901234567890";
    assert_eq!(longest.len(), TEXT_MAX);
    check(longest);
    check("0.00000000000000000000000000000000000001");
    check("9999999999999999999999999999999999999e-3");
    check("-999999999999999999999999999999999e+275");
    check("0.99999999999999999999999999999999e-322");
    let longer = "12345678901234567890123456789012345678901";
    assert_eq!(parse_f64(longer.as_bytes()), None);
    assert_eq!(parse_f32(longer.as_bytes()), None);
}

#[test]
fn a_text_outside_the_grammar_is_none() {
    for s in [
        "", "-", "+1", ".5", "1.", "1e", "1e+", "1e-", "e5", "1x", " 1", "1 ", "--1", "1.2.3",
        "1e5.0", "1e5e5", "inf", "nan", "NaN", "infinity", "0x10", "1,5", "-.5", "1.e5", "\u{0}",
    ] {
        assert_eq!(parse_f64(s.as_bytes()), None, "{s:?} as a double");
        assert_eq!(parse_f32(s.as_bytes()), None, "{s:?} as a single");
    }
    assert_eq!(parse_f64(&[b'1', 0xFF]), None);
}

#[test]
fn every_power_of_ten_and_of_two_in_reach() {
    for e in -330i32..=312 {
        check(&format!("1e{e}"));
        check(&format!("9.999999999999999e{e}"));
        check(&format!("-5e{e}"));
    }
    // 2^k and 2^k + 1 as integers: the first is exact, the second rounds from 2^53 and 2^24 on
    let mut v = 1u128;
    for _ in 0..126 {
        check(&format!("{v}"));
        check(&format!("{}", v + 1));
        check(&format!("{}", v - 1));
        v *= 2;
    }
}

#[test]
fn the_decimals_a_config_export_reads_back() {
    // write_float: 0..6 places of a single, read back as a single
    let mut lcg = Lcg(7);
    for _ in 0..600 {
        let v = f32::from_bits(lcg.below(1 << 32) as u32);
        if !v.is_finite() || v.abs() >= 1e9 {
            continue;
        }
        for places in 0..=6usize {
            check(&format!("{v:.places$}"));
        }
    }
}

#[test]
fn random_texts_of_the_grammar_get_the_bits_of_the_standard_library() {
    let mut lcg = Lcg(1);
    let mut s = String::new();
    for round in 0..4_000u32 {
        s.clear();
        if lcg.below(2) == 1 {
            s.push('-');
        }
        let int = 1 + lcg.below(16);
        lcg.digits(&mut s, int);
        if lcg.below(3) > 0 {
            s.push('.');
            let frac = 1 + lcg.below(14);
            lcg.digits(&mut s, frac);
        }
        // every fourth text near an edge of a double or of a single
        let e = match round % 8 {
            0 | 1 => None,
            2 | 3 => Some(lcg.below(61) as i64 - 30),
            4 => Some(lcg.below(60) as i64 - 345),
            5 => Some(lcg.below(40) as i64 + 275),
            6 => Some(lcg.below(40) as i64 - 65),
            _ => Some(lcg.below(30) as i64 + 15),
        };
        if let Some(e) = e {
            s.push(if lcg.below(2) == 1 { 'e' } else { 'E' });
            if e >= 0 && lcg.below(2) == 1 {
                s.push('+');
            }
            s.push_str(&format!("{e}"));
        }
        check(&s);
    }
}

#[test]
fn random_floats_read_back_from_their_shortest_and_their_long_text() {
    let mut lcg = Lcg(3);
    for _ in 0..1_500 {
        let bits = lcg.below(1 << 32) << 32 | lcg.below(1 << 32);
        let v = f64::from_bits(bits);
        if !v.is_finite() {
            continue;
        }
        // the shortest text of the double, and 17 digits with an exponent
        let short = format!("{v:e}");
        check(&short);
        assert_eq!(parse_f64(short.as_bytes()).map(f64::to_bits), Some(bits));
        check(&format!("{v:.16e}"));
        // a text halfway to the next double or nearly so: 30 digits
        check(&format!("{v:.29e}"));
        let w = f32::from_bits((bits >> 32) as u32);
        if w.is_finite() {
            let short = format!("{w:e}");
            assert_eq!(
                parse_f32(short.as_bytes()).map(f32::to_bits),
                Some(w.to_bits())
            );
            check(&format!("{w:.20e}"));
        }
    }
}
