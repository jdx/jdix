use super::{Error, Expr, Result};

pub(super) fn starts(bytes: &[u8]) -> bool {
    matches!(bytes, [b'0'..=b'9', ..] | [b'.', b'0'..=b'9', ..])
}

fn digits(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|b| b.is_ascii_digit()).count()
}

// A decimal point is required before an exponent. Only nonzero integer
// parts may omit fractional digits. In particular 0.field is a selection,
// and 01.2 is two literals, 01 and .2. Paths take precedence in the lexer.
pub(super) fn token_len(bytes: &[u8]) -> usize {
    let whole = digits(bytes);
    if bytes.get(whole) != Some(&b'.') || (whole > 1 && bytes[0] == b'0') {
        return whole;
    }
    let fraction = digits(&bytes[whole + 1..]);
    if fraction == 0 && bytes[0] == b'0' {
        return whole;
    }
    let n = whole + 1 + fraction;
    if !matches!(bytes.get(n), Some(b'e' | b'E')) {
        return n;
    }
    let start = n + 1 + usize::from(matches!(bytes.get(n + 1), Some(b'+' | b'-')));
    match digits(&bytes[start..]) {
        0 => n,
        len => start + len,
    }
}

pub(super) fn literal(text: &str) -> Result<Expr> {
    if !text.contains('.') {
        return Ok(Expr::Int(text.parse().map_err(|_| Error::Overflow)?));
    }
    // Limit the conversion cost of a single literal even in large modules.
    if text.len() > 1024 {
        return Err(Error::Limit);
    }
    let range = Error::Unsupported("out-of-range floating-point literal");
    let value: f64 = text.parse().map_err(|_| range.clone())?;
    // Stock Nix rejects non-finite results and decimal underflow. An
    // all-zero mantissa stays valid even with an extreme exponent.
    if !value.is_normal()
        && (value != 0.0
            || text
                .bytes()
                .take_while(|b| !matches!(b, b'e' | b'E'))
                .any(|b| matches!(b, b'1'..=b'9')))
    {
        return Err(range);
    }
    Ok(Expr::Float(value))
}
