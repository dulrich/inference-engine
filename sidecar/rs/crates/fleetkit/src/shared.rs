//! Crate-private pieces two feature modules share, so each exists once.

/// 2^53 - 1: the largest integer an f64 holds exactly (`Number.MAX_SAFE_INTEGER`).
#[cfg(any(feature = "js", feature = "jsout"))]
pub(crate) const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Percent-decodes `%XX` escapes once; `plus` maps `+` to a space. `None` for a malformed
/// escape (both bytes must be hex digits, so `%+1` fails as in JS) or non-UTF-8 output.
#[cfg(any(feature = "js", feature = "query"))]
pub(crate) fn percent_decode(s: &str, plus: bool) -> Option<String> {
    use crate::radix::digit;
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = digit(*bytes.get(i + 1)?, 16)?;
                let lo = digit(*bytes.get(i + 2)?, 16)?;
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            b'+' if plus => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}
