//! Shared with `build.rs`, which includes this file: the text it hashes must
//! not depend on how a checkout wrote its line endings, or a checkout of the
//! same sources finds every shader cache cold.

/// `text` with each CRLF as LF.
pub(crate) fn lf(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for (i, &b) in text.iter().enumerate() {
        if b != b'\r' || text.get(i + 1) != Some(&b'\n') {
            out.push(b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::lf;

    #[test]
    fn only_the_cr_of_a_crlf_goes() {
        assert_eq!(lf(b"a\r\nb\nc\rd\r\r\n\r"), b"a\nb\nc\rd\r\n\r");
        assert_eq!(lf(b"a\nb\n"), lf(b"a\r\nb\r\n"));
    }
}
