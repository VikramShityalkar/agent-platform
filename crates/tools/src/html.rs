//! Minimal HTML → text for `http_fetch`: drops `<script>`/`<style>`/comments and
//! tags, decodes common entities, collapses whitespace. Good enough for an LLM to
//! read a page; not a renderer.

#[must_use]
pub fn to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip whole <script>/<style> elements and comments.
            let rest = &lower[i..];
            let skip_to = if rest.starts_with("<!--") {
                rest.find("-->").map(|e| i + e + 3)
            } else if rest.starts_with("<script") {
                rest.find("</script")
                    .and_then(|e| lower[i + e..].find('>').map(|g| i + e + g + 1))
            } else if rest.starts_with("<style") {
                rest.find("</style")
                    .and_then(|e| lower[i + e..].find('>').map(|g| i + e + g + 1))
            } else {
                None
            };
            if let Some(j) = skip_to {
                i = j;
                out.push(' ');
                continue;
            }
            // Block-level tags become line breaks.
            let block = [
                "<p", "<br", "<div", "<li", "<h1", "<h2", "<h3", "<h4", "<tr", "</p", "</div",
                "</li", "</h",
            ]
            .iter()
            .any(|t| rest.starts_with(t));
            match rest.find('>') {
                Some(e) => {
                    i += e + 1;
                    out.push(if block { '\n' } else { ' ' });
                }
                None => break,
            }
            continue;
        }
        let ch_len = html[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&html[i..i + ch_len]);
        i += ch_len;
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    // Collapse runs of spaces; keep single line breaks.
    let mut result = String::with_capacity(decoded.len());
    for line in decoded.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() {
            result.push_str(&line);
            result.push('\n');
        }
    }
    result.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_scripts_and_entities() {
        let html = "<html><head><style>body{}</style><script>alert('x')</script></head>\
            <body><h1>Title</h1><!-- hidden --><p>Fish &amp; chips &lt;3</p><div>Two   spaces</div></body></html>";
        assert_eq!(to_text(html), "Title\nFish & chips <3\nTwo spaces");
    }

    #[test]
    fn plain_text_and_unicode_survive() {
        assert_eq!(to_text("héllo  wörld"), "héllo wörld");
        assert_eq!(to_text("a <b>bold</b> move"), "a bold move");
    }
}
