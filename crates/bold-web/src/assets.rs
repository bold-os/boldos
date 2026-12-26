//! The embedded page, script, style and help pages. Nothing is read from disk at run time: the release binary
//! carries every byte it serves. The script is `ui/dist/app.js`, compiled from `ui/src/app.ts` by the pinned
//! `typescript` (`ui/package.json`) and committed, so cargo builds without Node; `scripts/ci.sh` checks it is
//! current when node is present.

pub const INDEX_HTML: &[u8] = include_bytes!("../ui/static/index.html");
pub const STYLE_CSS: &[u8] = include_bytes!("../ui/static/style.css");
pub const APP_JS: &[u8] = include_bytes!("../ui/dist/app.js");
/// The app icon, generated from `assets/icon/appicon.svg` by `scripts/icon.mts` (do not edit either file by hand).
pub const FAVICON_SVG: &[u8] = include_bytes!("../ui/static/favicon.svg");
pub const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("../ui/static/apple-touch-icon.png");

/// Help pages: `(name, title, markdown)`. Each is served as `/help/<name>` (HTML) and `/help/<name>.md`.
pub const HELP: [(&str, &str, &str); 3] = [
    ("start", "Getting started", include_str!("../help/start.md")),
    (
        "approvals",
        "Approvals and the passphrase",
        include_str!("../help/approvals.md"),
    ),
    (
        "api",
        "The dashboard HTTP API",
        include_str!("../help/api.md"),
    ),
];

/// The title and markdown of one help page.
pub fn help(name: &str) -> Option<(&'static str, &'static str)> {
    HELP.iter()
        .find(|(n, _, _)| *n == name)
        .map(|&(_, title, md)| (title, md))
}

/// `/llms.txt` (llmstxt.org): a title, a summary, and links to the markdown twins.
pub fn llms_txt() -> String {
    let mut t = String::from(
        "# BoldOS dashboard\n\n> The local web dashboard of BoldOS, an always-on AI home lab for a Mac. \
         Agents should use the `boldos` CLI with `--json`; these pages explain the dashboard.\n\n## Help\n\n",
    );
    for (name, title, _) in HELP {
        t.push_str(&format!("- [{title}](/help/{name}.md)\n"));
    }
    t
}

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            _ => o.push(c),
        }
    }
    o
}

/// Inline: everything escaped; text between backticks becomes `<code>`.
fn inline(s: &str) -> String {
    s.split('`')
        .enumerate()
        .map(|(i, part)| {
            if i % 2 == 1 {
                format!("<code>{}</code>", escape(part))
            } else {
                escape(part)
            }
        })
        .collect()
}

/// The small markdown subset the help pages use: `#`/`##` headings, `-` and `1.` lists, paragraphs.
pub fn render_help(title: &str, md: &str) -> String {
    let mut body = String::new();
    let mut list: Option<&str> = None;
    let mut para = false;
    let close = |body: &mut String, list: &mut Option<&str>, para: &mut bool| {
        if let Some(tag) = list.take() {
            body.push_str(&format!("</{tag}>\n"));
        }
        if *para {
            body.push_str("</p>\n");
            *para = false;
        }
    };
    for line in md.lines() {
        let numbered = line
            .split_once(". ")
            .filter(|(n, _)| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
        if let Some(h) = line.strip_prefix("## ") {
            close(&mut body, &mut list, &mut para);
            body.push_str(&format!("<h2>{}</h2>\n", inline(h)));
        } else if let Some(h) = line.strip_prefix("# ") {
            close(&mut body, &mut list, &mut para);
            body.push_str(&format!("<h1>{}</h1>\n", inline(h)));
        } else if let Some((tag, item)) = line
            .strip_prefix("- ")
            .map(|i| ("ul", i))
            .or(numbered.map(|(_, i)| ("ol", i)))
        {
            if list != Some(tag) {
                close(&mut body, &mut list, &mut para);
                body.push_str(&format!("<{tag}>\n"));
                list = Some(tag);
            }
            body.push_str(&format!("<li>{}</li>\n", inline(item)));
        } else if line.trim().is_empty() {
            close(&mut body, &mut list, &mut para);
        } else {
            if list.is_some() {
                close(&mut body, &mut list, &mut para);
            }
            body.push_str(if para { "\n" } else { "<p>" });
            para = true;
            body.push_str(&inline(line));
        }
    }
    close(&mut body, &mut list, &mut para);
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{} - BoldOS</title>\
         <link rel=\"icon\" href=\"/favicon.svg\" type=\"image/svg+xml\">\
         <link rel=\"stylesheet\" href=\"/style.css\"></head><body><main class=\"help\">\
         <p><a href=\"/\">Dashboard</a></p>\n{body}</main></body></html>\n",
        escape(title)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_escaped_and_twinned() {
        let h = render_help("<x>", "# A <b>\n\n- `<script>`\n1. one\n\ntext & more");
        assert!(h.contains("<h1>A &lt;b&gt;</h1>"));
        assert!(h.contains("<li><code>&lt;script&gt;</code></li>"));
        assert!(h.contains("<ol>\n<li>one</li>"));
        assert!(h.contains("<p>text &amp; more</p>"));
        assert!(!h.contains("<script>") && !h.contains("<x>"));
        for (name, _, _) in HELP {
            assert!(help(name).is_some());
            assert!(llms_txt().contains(&format!("/help/{name}.md")));
        }
    }
}
