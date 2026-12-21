//! Some terminal applications print indented hard lines even inside a single
//! URL. Only remove a margin at the edge with evidence of a query continuing
//! on the next row. Never decode or rewrite the selected URL itself.
pub(crate) fn query_indent(
    copied: &str,
    right_gap: usize,
    next: &str,
    next_end: usize,
) -> Option<usize> {
    if right_gap > 3 || !next.starts_with(' ') {
        return None;
    }
    let rest = next.trim_start_matches(' ');
    let indent = next.len() - rest.len();
    if indent > 4 || indent >= next_end {
        return None;
    }
    let token = copied
        .trim_end_matches(' ')
        .rsplit(char::is_whitespace)
        .next()?;
    let body = token
        .strip_prefix("https://")
        .or_else(|| token.strip_prefix("http://"))?;
    let (path, query) = body.split_once('?')?;
    if path.is_empty() || path.starts_with('/') || !query.contains('=') {
        return None;
    }
    let tail = rest.split(char::is_whitespace).next()?;
    if tail.is_empty()
        || token.len() + tail.len() > 8192
        || !tail
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._~%/+&=?#:".contains(&c))
        || tail.contains("://")
    {
        return None;
    }
    // A parameter or percent escape can itself straddle the row boundary.
    let parameter = tail
        .split('&')
        .skip(1)
        .any(|part| part.split_once('=').is_some_and(|(key, _)| !key.is_empty()));
    let escape = tail
        .as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit());
    let split_escape = query.rsplit_once('%').is_some_and(|(_, digits)| {
        digits.len() < 2
            && digits.bytes().all(|c| c.is_ascii_hexdigit())
            && tail
                .bytes()
                .take(2)
                .take_while(u8::is_ascii_hexdigit)
                .count()
                >= 2 - digits.len()
    });
    (parameter || escape || split_escape || (query.ends_with('&') && tail.contains('=')))
        .then_some(indent)
}
