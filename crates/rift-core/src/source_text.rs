//! Decode a complete Python file before selecting ranges or splitting lines.

use std::{borrow::Cow, io, path::Path};

use rift_error::{RiftError, errors};
use rift_protocol::index::{SourceByteMap, SourceEncoding};

const BOM: &[u8] = b"\xef\xbb\xbf";

/// Whether this path can carry a Python encoding declaration.
#[must_use]
pub fn python_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("py" | "pyi" | "pyw")
    )
}

fn invalid(path: &Path, detail: impl Into<String>) -> RiftError {
    errors::index::workspace_invalid_source()
        .path(path)
        .source(io::Error::new(io::ErrorKind::InvalidData, detail.into()))
        .error()
}

// PEP 263 permits a second line only after a blank or comment-only first line.
fn declaration(mut bytes: &[u8]) -> Option<&[u8]> {
    for _ in 0..2 {
        let end = bytes
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))
            .unwrap_or(bytes.len());
        let (line, rest) = bytes.split_at(end);
        bytes = if let Some(tail) = rest.strip_prefix(b"\r\n") {
            tail
        } else {
            rest.get(1..).unwrap_or_default()
        };
        let start = line
            .iter()
            .position(|byte| !matches!(byte, b' ' | b'\t' | 12))
            .unwrap_or(line.len());
        let line = &line[start..];
        if line.is_empty() {
            continue;
        }
        let comment = line.strip_prefix(b"#")?;
        for (index, word) in comment.windows(6).enumerate() {
            if word != b"coding" {
                continue;
            }
            let [b':' | b'=', rest @ ..] = &comment[index + 6..] else {
                continue;
            };
            let start = rest
                .iter()
                .position(|byte| !matches!(byte, b' ' | b'\t'))
                .unwrap_or(rest.len());
            let name = &rest[start..];
            let length = name
                .iter()
                .take_while(|&&byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                })
                .count();
            if length != 0 {
                return Some(&name[..length]);
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Codec {
    Utf8,
    Ascii,
    Single(SourceEncoding),
}

fn codec(path: &Path, bytes: &[u8]) -> Result<Codec, RiftError> {
    if !python_path(path) {
        return Ok(Codec::Utf8);
    }
    let body = bytes.strip_prefix(BOM);
    let Some(name) = declaration(body.unwrap_or(bytes)) else {
        return Ok(Codec::Utf8);
    };
    let name = String::from_utf8_lossy(name)
        .to_ascii_lowercase()
        .replace('_', "-");
    if body.is_some() && !(name == "utf-8" || name.starts_with("utf-8-")) {
        return Err(invalid(
            path,
            format!("UTF-8 byte order mark conflicts with Python source encoding {name}"),
        ));
    }
    let encoding = match name.as_str() {
        "utf-8" | "utf8" | "utf" | "u8" | "utf-8-sig" => Codec::Utf8,
        "ascii" | "us-ascii" | "646" | "ansi-x3.4-1968" => Codec::Ascii,
        "iso-8859-1" | "iso8859-1" | "iso8859" | "iso-8859" | "latin-1" | "latin1" | "latin"
        | "l1" | "8859" | "cp819" | "ibm819" => Codec::Single(SourceEncoding::Latin1),
        "cp1252" | "windows-1252" | "1252" => Codec::Single(SourceEncoding::Windows1252),
        _ => {
            return Err(invalid(
                path,
                format!("unsupported Python source encoding {name}"),
            ));
        }
    };
    Ok(encoding)
}

const WINDOWS_C1: [char; 32] = [
    '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', '\0', '‘',
    '’', '“', '”', '•', '\u{2013}', '\u{2014}', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
];

/// Reads Python's encoding declaration from the original bytes. UTF-8 files
/// keep their byte offsets, including the bytes of a leading UTF-8 signature.
///
/// # Errors
/// Names the path for an unsupported declaration, a conflicting signature or invalid bytes.
pub fn decode<'a>(path: &Path, bytes: &'a [u8]) -> Result<Cow<'a, str>, RiftError> {
    decode_bytes(path, Cow::Borrowed(bytes), usize::MAX)
}

/// Decodes a bounded file read, reusing the input allocation for UTF-8.
///
/// # Errors
/// Returns the errors of `decode` or refuses input or decoded text over the byte limit.
pub fn decode_owned(path: &Path, bytes: Vec<u8>, maximum: usize) -> Result<String, RiftError> {
    decode_bytes(path, Cow::Owned(bytes), maximum).map(Cow::into_owned)
}

fn decode_bytes<'a>(
    path: &Path,
    bytes: Cow<'a, [u8]>,
    maximum: usize,
) -> Result<Cow<'a, str>, RiftError> {
    let too_large = || invalid(path, format!("source exceeds {maximum} bytes"));
    if bytes.len() > maximum {
        return Err(too_large());
    }
    match codec(path, &bytes)? {
        Codec::Single(encoding) => {
            let mut text = String::with_capacity(bytes.len());
            for &byte in bytes.iter() {
                let ch = if encoding == SourceEncoding::Windows1252 && (0x80..=0x9f).contains(&byte)
                {
                    let ch = WINDOWS_C1[usize::from(byte - 0x80)];
                    if ch == '\0' {
                        return Err(invalid(path, "undefined Windows-1252 byte"));
                    }
                    ch
                } else {
                    char::from(byte)
                };
                if ch.len_utf8() > maximum - text.len() {
                    return Err(too_large());
                }
                if text.len() + ch.len_utf8() > text.capacity() && text.capacity() > maximum / 2 {
                    text.reserve_exact(maximum - text.len());
                }
                text.push(ch);
            }
            Ok(Cow::Owned(text))
        }
        Codec::Ascii if !bytes.is_ascii() => Err(invalid(path, "non-ASCII byte in ASCII source")),
        Codec::Utf8 | Codec::Ascii => match bytes {
            Cow::Borrowed(bytes) => std::str::from_utf8(bytes).map(Cow::Borrowed),
            Cow::Owned(bytes) => String::from_utf8(bytes)
                .map(Cow::Owned)
                .map_err(|error| error.utf8_error()),
        }
        .map_err(|error| {
            errors::index::workspace_invalid_source()
                .path(path)
                .source(error)
                .error()
        }),
    }
}

/// Checks a caller's decoded analysis view and builds a map before any source cut.
///
/// # Errors
/// Refuses a string that cannot represent a file in its declared encoding.
pub fn byte_map(path: &Path, text: &str) -> Result<Option<SourceByteMap>, RiftError> {
    let encoding = match codec(path, text.as_bytes())? {
        Codec::Ascii if !text.is_ascii() => return Err(invalid(path, "non-ASCII source")),
        Codec::Ascii | Codec::Utf8 => return Ok(None),
        Codec::Single(encoding) => encoding,
    };
    let mut continuations = vec![0u32; text.len().div_ceil(32)];
    for (index, ch) in text.char_indices() {
        let valid = match encoding {
            SourceEncoding::Latin1 => u32::from(ch) <= 255,
            SourceEncoding::Windows1252 => {
                ch.is_ascii() || ('\u{a0}'..='ÿ').contains(&ch) || WINDOWS_C1.contains(&ch)
            }
        };
        if !valid {
            return Err(invalid(
                path,
                "character outside the declared source encoding",
            ));
        }
        for delta in 1..ch.len_utf8() {
            let offset = index + delta;
            continuations[offset / 32] |= 1 << (offset % 32);
        }
    }
    let mut skipped = 0u64;
    let ranks = continuations
        .chunks(16)
        .map(|chunk| {
            let rank = skipped;
            skipped += chunk
                .iter()
                .map(|word| u64::from(word.count_ones()))
                .sum::<u64>();
            rank
        })
        .collect();
    Ok(Some(SourceByteMap {
        encoding,
        original_bytes: text.len() as u64 - skipped,
        continuations,
        ranks,
    }))
}

/// Restores the exact bytes for a whole decoded source. This also handles
/// selections that are valid UTF-8 by accident in the original encoding.
///
/// # Errors
/// Refuses a string that is not representable in the declared encoding.
pub fn original_bytes<'a>(path: &Path, text: &'a str) -> Result<Cow<'a, [u8]>, RiftError> {
    let Codec::Single(encoding) = codec(path, text.as_bytes())? else {
        return Ok(Cow::Borrowed(text.as_bytes()));
    };
    let mut bytes = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let byte = if encoding == SourceEncoding::Windows1252
            && !ch.is_ascii()
            && !('\u{a0}'..='ÿ').contains(&ch)
        {
            WINDOWS_C1
                .iter()
                .position(|&entry| entry == ch)
                .and_then(|index| u8::try_from(index + 128).ok())
        } else {
            u8::try_from(u32::from(ch)).ok()
        };
        bytes.push(
            byte.ok_or_else(|| invalid(path, "character outside the declared source encoding"))?,
        );
    }
    Ok(Cow::Owned(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_comment_in_the_first_two_eligible_lines_sets_the_codec() {
        let path = Path::new("module.py");
        for prefix in ["#!/usr/bin/python\r\n", "  \t\r", ""] {
            let mut raw = format!("{prefix}  # coding=LaTiN_1\n").into_bytes();
            raw.push(0x80);
            assert!(decode(path, &raw).expect("Latin-1").ends_with('\u{80}'));
        }
        for raw in [
            b"x = 1\n# coding: latin-1\n\xff".as_slice(),
            b"\n\n# coding: latin-1\n\xff",
            b"# coding: ascii\n\xff",
        ] {
            assert!(decode(path, raw).is_err());
        }
        let utf8 = b"\xef\xbb\xbf# coding: utf-8\n";
        assert_eq!(decode(path, utf8).expect("UTF-8").as_bytes(), utf8);
        assert!(decode(Path::new("module.rs"), b"# coding: latin-1\n\xff").is_err());
    }
}
