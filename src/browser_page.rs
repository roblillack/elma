//! A message as a page for the browser, which gets to see the layout and the
//! images that are lost in the terminal.
//!
//! Whoever wrote the message has no business running anything on this computer,
//! nor learning that the message is being read.  The page therefore starts with
//! a policy that rules out scripts and, unless the user wants it, everything
//! that is not part of the message.

use crate::{
    backend::MailBackend,
    mail_html::{escape, for_browser},
    model::{MessageAttachment, MessageContent},
};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use std::collections::HashMap;

/// The page for a message, or `None` if there is no HTML in it.
///
/// Images that are part of the message may have to be downloaded, so this
/// belongs on a worker thread.
pub(crate) fn build(
    subject: &str,
    content: &MessageContent,
    backend: &dyn MailBackend,
    is_remote_allowed: bool,
) -> Option<String> {
    let is = |content_type: &str, expected: &str| {
        let content_type = content_type.split(';').next().unwrap_or_default();
        content_type.trim().eq_ignore_ascii_case(expected)
    };
    if !content
        .body_parts()
        .any(|part| is(&part.content_type, "text/html"))
    {
        return None;
    }

    let mut images = HashMap::new();
    let mut image = |id: &str| {
        let attachment = content
            .attachments
            .iter()
            .find(|attachment| attachment.content_id.as_deref() == Some(id))?;
        images
            .entry(id.to_string())
            .or_insert_with(|| data_url(attachment, backend))
            .clone()
    };

    // In front of everything the sender wrote: the policy only applies to what
    // comes after it.  The browser adds the attributes of the `<html>` and the
    // `<body>` that follow to the page it has already begun.
    let mut page = format!(
        "<!DOCTYPE html>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\n\
         <meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <title>{}</title>\n",
        policy(is_remote_allowed),
        escape(subject)
    );
    for part in content.body_parts() {
        let source = String::from_utf8_lossy(&part.content);
        if is(&part.content_type, "text/html") {
            page.push_str(&for_browser(&source, is_remote_allowed, &mut image));
        } else if is(&part.content_type, "text/plain") {
            page.push_str("<pre style=\"white-space: pre-wrap\">");
            page.push_str(&escape(&source));
            page.push_str("</pre>");
        }
        page.push('\n');
    }
    Some(page)
}

fn policy(is_remote_allowed: bool) -> String {
    let remote = if is_remote_allowed {
        " https: http:"
    } else {
        ""
    };
    format!(
        "default-src 'none'; img-src data:{remote}; media-src data:{remote}; \
         font-src data:{remote}; style-src 'unsafe-inline'{remote}; \
         form-action 'none'; base-uri 'none'"
    )
}

/// An image as a URL that has all of it, or `None` if it is something else or
/// not to be had.
fn data_url(attachment: &MessageAttachment, backend: &dyn MailBackend) -> Option<String> {
    let mime_type = attachment.mime_type.split(';').next()?.trim();
    let is_name = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '+' | '-' | '.');
    let (major, _) = mime_type.split_once('/')?;
    if !major.eq_ignore_ascii_case("image") || !mime_type.chars().all(is_name) {
        return None;
    }
    let data = match (&attachment.data, &attachment.blob_id) {
        (Some(data), _) => BASE64.encode(data),
        (None, Some(blob_id)) => BASE64.encode(backend.fetch_attachment_blob(blob_id).ok()?),
        (None, None) => return None,
    };
    Some(format!("data:{mime_type};base64,{data}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::MessageContentPart, test_harness::FixtureBackend};

    fn part(content_type: &str, content: &str) -> MessageContentPart {
        MessageContentPart {
            content_type: content_type.to_string(),
            content: content.as_bytes().to_vec(),
            superseded: false,
        }
    }

    fn image(id: &str, mime_type: &str, data: Option<&[u8]>) -> MessageAttachment {
        MessageAttachment {
            filename: None,
            mime_type: mime_type.to_string(),
            size: 0,
            data: data.map(<[u8]>::to_vec),
            blob_id: data.is_none().then(|| "blob".to_string()),
            inline: true,
            content_id: Some(id.to_string()),
        }
    }

    /// What the page for this HTML has after the headers Elma puts in front.
    fn shown(html: &str, is_remote_allowed: bool) -> String {
        let content = MessageContent {
            parts: vec![part("text/html; charset=utf-8", html)],
            attachments: vec![
                image("logo@example.com", "image/png", Some(b"png")),
                image("a&b", "IMAGE/GIF", None),
                image("page", "text/html", Some(b"<script>")),
                image("odd", "image/x\"onload=\"x", Some(b"x")),
            ],
            ..Default::default()
        };
        let page = build("Hi", &content, &FixtureBackend::empty(), is_remote_allowed).unwrap();
        let (_, body) = page.split_once("</title>\n").expect("a title");
        body.trim_end().to_string()
    }

    #[test]
    fn the_policy_comes_before_anything_from_the_message() {
        let content = MessageContent {
            parts: vec![part("text/html", "<p>Hi")],
            ..Default::default()
        };
        let subject = "</title><script>x</script>";
        let page = |is_remote_allowed| {
            build(
                subject,
                &content,
                &FixtureBackend::empty(),
                is_remote_allowed,
            )
            .unwrap()
        };
        let (before, _) = page(false)
            .split_once("<title>")
            .map(|(before, after)| (before.to_string(), after.to_string()))
            .unwrap();
        assert!(
            before.contains("default-src 'none'; img-src data:;"),
            "{before}"
        );
        assert!(!before.contains("http:"), "{before}");
        assert!(!page(false).contains("<script"));

        let allowed = page(true);
        assert!(allowed.contains("img-src data: https: http:;"), "{allowed}");
        assert!(allowed.contains("default-src 'none'"), "{allowed}");
        assert!(!allowed.contains("script-src"), "{allowed}");
    }

    #[test]
    fn the_layout_is_left_as_it_is() {
        let html = "<html lang=de><head><style>p > a { color: red }</style></head>\
                    <body bgcolor=\"#eee\"><table width=600><tr><td>A &amp; B</table></body></html>";
        assert_eq!(shown(html, false), html);
    }

    #[test]
    fn what_could_run_or_lead_elsewhere_is_removed() {
        for (html, expected) in [
            ("<script>x</script><p onclick=\"x\">a</p>", "<p>a</p>"),
            (
                "<meta http-equiv=refresh content=\"0;url=https://x/\">a",
                "a",
            ),
            ("<base href=\"https://x/\">a", "a"),
            ("<iframe src=\"https://x/\"></iframe><embed src=x>a", "a"),
            ("<svg><script>x</script></svg>a", "a"),
            ("<a href=\"javascript:x\">a</a>", "<a>a</a>"),
            ("<noscript>a</noscript>", "a"),
            ("<!--[if mso]>x<![endif]-->a", "a"),
            ("<link rel=stylesheet href=\"https://x/\">a", "a"),
        ] {
            assert_eq!(shown(html, false), expected, "{html}");
        }
        assert_eq!(
            shown(
                "<link rel=stylesheet onload=x href=\"https://x/\"><link rel=preload href=y>",
                true
            ),
            "<link rel=stylesheet href=\"https://x/\">"
        );
    }

    /// Not all browsers wait for the policy before they load the first images.
    #[test]
    fn remote_images_are_removed_unless_they_are_allowed() {
        let html = "<img src=\"https://x/a.png\" srcset=\"https://x/b.png 2x\" alt=\"A\">\
                    <td background='//x/c.png' width=5><a href=\"https://x/\">a</a>";
        assert_eq!(
            shown(html, false),
            "<img alt=\"A\"><td width=5><a href=\"https://x/\">a</a>"
        );
        assert_eq!(shown(html, true), html);
    }

    #[test]
    fn images_in_the_message_become_part_of_the_page() {
        let png = "data:image/png;base64,cG5n";
        // What the fixture has for any blob.
        let gif = format!(
            "data:IMAGE/GIF;base64,{}",
            BASE64.encode("fixture attachment payload")
        );
        for (html, expected) in [
            (
                "<img src=\"cid:logo@example.com\">",
                format!("<img src=\"{png}\">"),
            ),
            (
                "<img src=CID:logo%40example.com>",
                format!("<img src={png}>"),
            ),
            ("<img src='cid:a&amp;b'>", format!("<img src='{gif}'>")),
            (
                "<td style=\"background: url(&quot;cid:logo@example.com&quot;) red\">",
                format!("<td style=\"background: url(&quot;{png}&quot;) red\">"),
            ),
            (
                "<style>p { background: url(cid:logo@example.com) }</style>",
                format!("<style>p {{ background: url({png}) }}</style>"),
            ),
        ] {
            assert_eq!(shown(html, false), expected);
        }
        for html in [
            "<img src=\"cid:unknown\">",
            "<img src=\"cid:page\">",
            "<img src=\"cid:odd\">",
            "<a href=\"cid:logo@example.com\">a</a>",
            "cid:logo@example.com",
        ] {
            assert_eq!(shown(html, false), html);
        }
    }

    #[test]
    fn text_between_the_html_is_shown_as_it_is() {
        let mut content = MessageContent {
            parts: vec![part("text/plain", "a < b")],
            ..Default::default()
        };
        let backend = FixtureBackend::empty();
        assert_eq!(build("", &content, &backend, false), None);
        content.parts.push(part("text/html", "<p>c</p>"));
        let page = build("", &content, &backend, false).unwrap();
        assert!(page.contains(">a &lt; b</pre>\n<p>c</p>"), "{page}");
    }
}
