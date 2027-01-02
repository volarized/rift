//! Decoded property names shared by declarations and literal accesses.

use std::borrow::Cow;

/// The value of a quoted ECMAScript property name, or its unquoted spelling.
/// Invalid escapes and unpaired UTF-16 surrogates have no addressable name.
/// Work and allocation are linear in the admitted token's length.
#[must_use]
pub fn ecmascript_property_name(written: &str) -> Option<Cow<'_, str>> {
    let Some(quote @ (b'\'' | b'"')) = written.as_bytes().first().copied() else {
        if written.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            return numeric_key(written).map(Cow::Owned);
        }
        return Some(Cow::Borrowed(written));
    };
    if written.len() < 2 || written.as_bytes().last() != Some(&quote) {
        return None;
    }
    let interior = &written[1..written.len() - 1];
    if !interior.contains('\\') {
        return Some(Cow::Borrowed(interior));
    }
    let mut units = Vec::with_capacity(interior.len());
    let mut chars = interior.chars().peekable();
    while let Some(mut letter) = chars.next() {
        if letter == '\\' {
            letter = match chars.next()? {
                'x' => {
                    units.push(u16::try_from(hex(&mut chars, 2)?).ok()?);
                    continue;
                }
                'u' if chars.peek() == Some(&'{') => {
                    chars.next();
                    let mut value = 0_u32;
                    let mut digits = 0;
                    loop {
                        let digit = chars.next()?;
                        if digit == '}' {
                            break;
                        }
                        digits += 1;
                        value = value.checked_mul(16)?.checked_add(digit.to_digit(16)?)?;
                    }
                    if digits == 0 {
                        return None;
                    }
                    char::from_u32(value)?
                }
                'u' => {
                    units.push(u16::try_from(hex(&mut chars, 4)?).ok()?);
                    continue;
                }
                '\n' | '\u{2028}' | '\u{2029}' => continue,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    continue;
                }
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                '0' if chars.peek().is_none_or(|next| !next.is_ascii_digit()) => '\0',
                '0'..='9' => return None,
                other => other,
            };
        }
        units.extend_from_slice(letter.encode_utf16(&mut [0; 2]));
    }
    String::from_utf16(&units).ok().map(Cow::Owned)
}

/// Numeric tokens use their value as a property key. A quoted number never
/// reaches this function. Do not equate integers outside the safe range using
/// their source digits, since Number may have rounded them.
fn numeric_key(written: &str) -> Option<String> {
    let digits = written.replace('_', "");
    let integer = digits.strip_suffix('n').unwrap_or(&digits);
    let radix = match integer.as_bytes() {
        [b'0', b'x' | b'X', ..] => Some(16),
        [b'0', b'b' | b'B', ..] => Some(2),
        [b'0', b'o' | b'O', ..] => Some(8),
        [b'0', b'0'..=b'9', ..] => return None,
        _ => None,
    };
    let value = if let Some(radix) = radix {
        u64::from_str_radix(&integer[2..], radix).ok()?
    } else if integer.contains(['.', 'e', 'E']) {
        let value = integer.parse::<f64>().ok()?;
        if !value.is_finite() || value > 9_007_199_254_740_991.0 {
            return None;
        }
        return Some(if value != 0.0 && value < 1e-6 {
            format!("{value:e}")
        } else {
            value.to_string()
        });
    } else {
        integer.parse::<u64>().ok()?
    };
    (digits.ends_with('n') || value <= 9_007_199_254_740_991).then(|| value.to_string())
}

/// The internal qualified name of one decoded key. Quoting keeps a key's dots
/// distinct from the dots between enclosing declarations; addresses use the key itself.
#[must_use]
pub fn ecmascript_qualified_name(parent: &str, name: &str) -> String {
    let name = if !(parent.is_empty() && name.starts_with(['"', '\'']))
        && name.contains(['.', '"', '\\', '['])
    {
        serde_json::Value::String(name.to_owned()).to_string()
    } else {
        name.to_owned()
    };
    if parent.is_empty() {
        name
    } else {
        format!("{parent}.{name}")
    }
}

fn hex(chars: &mut impl Iterator<Item = char>, digits: usize) -> Option<u32> {
    let mut value = 0;
    for _ in 0..digits {
        value = value * 16 + chars.next()?.to_digit(16)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_keys_compare_values() {
        for token in ["0x194", "0o624", "0b110010100", "4_04", "404", "4.04e2"] {
            assert_eq!(ecmascript_property_name(token).as_deref(), Some("404"));
        }
        assert_eq!(
            ecmascript_property_name("'0x194'").as_deref(),
            Some("0x194")
        );
        assert_eq!(ecmascript_property_name("0x20000000000001"), None);
        for written in [r"'x.y'", r"'x\x2ey'", r"'x\u002ey'", r"'x\u{2e}y'"] {
            assert_eq!(ecmascript_property_name(written).as_deref(), Some("x.y"));
        }
        assert_eq!(
            ecmascript_property_name(r"'\uD83D\uDE00'").as_deref(),
            Some("😀")
        );
        assert_eq!(ecmascript_property_name(r"'\uD800'"), None);
        assert_eq!(ecmascript_property_name(r"'\xzz'"), None);
    }
}
