//! Leaving a mailing list the way its `List-Unsubscribe` header offers
//! (RFC 2369), without a page to click through if it can be helped
//! (RFC 8058).

use crate::mailto::Mailto;
use anyhow::{Context, Result, bail};
use lettre::Address;
use std::time::Duration;
use url::Url;

/// How long the list's server may take to answer.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A way off a mailing list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unsubscribe {
    /// A request to this address is all it takes.
    OneClick(Url),
    /// An email, of which the first recipient is the one that counts.
    Mail {
        to: String,
        subject: String,
        body: String,
    },
    /// A page to open in the browser.
    Web(Url),
}

impl Unsubscribe {
    /// The way that asks the least of the user, of those the headers of a
    /// message offer.
    pub(crate) fn from_headers(headers: &[(String, String)]) -> Option<Self> {
        let values = |name: &'static str| {
            headers
                .iter()
                .filter(move |(known, _)| known.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        // A URL too long for a line may have been folded.
        let urls: Vec<String> = values("List-Unsubscribe")
            .flat_map(|value| value.split('<').skip(1))
            .filter_map(|rest| rest.split_once('>'))
            .map(|(url, _)| url.split_whitespace().collect())
            .collect();
        let web = |schemes: &[&str]| {
            urls.iter()
                .filter_map(|url| Url::parse(url).ok())
                .find(|url| schemes.contains(&url.scheme()) && url.host_str().is_some())
        };

        let one_click = values("List-Unsubscribe-Post").any(|value| {
            value
                .trim()
                .eq_ignore_ascii_case("List-Unsubscribe=One-Click")
        });
        if one_click && let Some(url) = web(&["https"]) {
            return Some(Self::OneClick(url));
        }
        let mail = urls.iter().filter_map(|url| Mailto::parse(url));
        if let Some((to, mail)) = mail
            .filter_map(|mail| Some((mail.to.first()?.clone(), mail)))
            .find(|(to, _)| to.parse::<Address>().is_ok())
        {
            let or_default = |text: String| match text.as_str() {
                "" => "unsubscribe".to_string(),
                _ => text,
            };
            return Some(Self::Mail {
                to,
                subject: or_default(mail.subject),
                body: or_default(mail.body),
            });
        }
        web(&["https", "http"]).map(Self::Web)
    }

    /// What to ask before going through with it.
    pub(crate) fn question(&self) -> String {
        let host = |url: &Url| url.host_str().unwrap_or_default().to_string();
        match self {
            Self::OneClick(url) => {
                format!("Unsubscribe with a request to {}? (y/n)", host(url))
            }
            Self::Mail { to, .. } => format!("Unsubscribe with an email to {to}? (y/n)"),
            Self::Web(url) => {
                format!("Open the page to unsubscribe at {}? (y/n)", host(url))
            }
        }
    }
}

/// Make the one request that ends a subscription.
///
/// Redirects are not followed: RFC 8058 has none, and the request would
/// become another one, to a server the user has not agreed to.
pub(crate) fn request(url: &Url) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("unable to start the request")?;
    let status = runtime.block_on(async {
        let response = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("Elma/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("unable to build an HTTP client")?
            .post(url.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body("List-Unsubscribe=One-Click")
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok::<_, anyhow::Error>(response.status())
    })?;
    if !status.is_success() {
        bail!("the server answered {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(list: &str, post: Option<&str>) -> Option<Unsubscribe> {
        let mut headers = vec![("list-unsubscribe".to_string(), list.to_string())];
        headers.extend(post.map(|post| ("List-Unsubscribe-Post".to_string(), post.to_string())));
        Unsubscribe::from_headers(&headers)
    }

    fn url(url: &str) -> Url {
        Url::parse(url).expect("a URL")
    }

    fn mail(to: &str, subject: &str, body: &str) -> Unsubscribe {
        Unsubscribe::Mail {
            to: to.to_string(),
            subject: subject.to_string(),
            body: body.to_string(),
        }
    }

    #[test]
    fn the_least_laborious_way_is_chosen() {
        const BOTH: &str = "<mailto:leave@example.com?subject=out>, <https://example.com/u?a=1>";
        const POST: Option<&str> = Some("List-Unsubscribe=One-Click");
        let page = url("https://example.com/u?a=1");

        assert_eq!(found(BOTH, POST), Some(Unsubscribe::OneClick(page.clone())));
        assert_eq!(
            found(BOTH, None),
            Some(mail("leave@example.com", "out", "unsubscribe"))
        );
        assert_eq!(
            found("<https://example.com/u?a=1>", None),
            Some(Unsubscribe::Web(page.clone()))
        );
        assert_eq!(
            found("(a comment) <https://example.com/ u?a=1>", None),
            Some(Unsubscribe::Web(page))
        );
        // Unencrypted, a request could be anybody's.
        assert_eq!(
            found("<http://example.com/u>", POST),
            Some(Unsubscribe::Web(url("http://example.com/u")))
        );
    }

    #[test]
    fn only_the_first_recipient_gets_mail() {
        assert_eq!(
            found(
                "<mailto:a@example.com,b@example.com?cc=c@example.com&body=x>",
                None
            ),
            Some(mail("a@example.com", "unsubscribe", "x"))
        );
    }

    #[test]
    fn what_cannot_be_followed_is_not_offered() {
        for list in [
            "",
            "NO",
            "https://example.com/u",
            "<file:///etc/passwd>",
            "<javascript:alert(1)>",
            "<mailto:>",
            "<mailto:nobody>",
            "<https://>",
            "<unfinished",
        ] {
            assert_eq!(found(list, None), None, "{list}");
        }
        assert_eq!(Unsubscribe::from_headers(&[]), None);
    }

    /// Have a server on loopback answer a request with `status`, and hand back
    /// what it was.
    fn request_answered_with(status: &str) -> (Result<()>, String) {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let port = listener.local_addr().expect("an address").port();
        let answer = format!(
            "HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:{port}/other\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("a connection");
            let mut reader = BufReader::new(&stream);
            let mut seen = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("a header");
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("a length");
                }
                seen.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("the body");
            seen.push_str(&String::from_utf8_lossy(&body));
            (&stream).write_all(answer.as_bytes()).expect("an answer");
            seen
        });
        let result = request(&url(&format!("http://127.0.0.1:{port}/leave?id=7")));
        (result, server.join().expect("the server"))
    }

    #[test]
    fn one_request_is_all_it_takes() {
        let (result, seen) = request_answered_with("200 OK");
        result.expect("unsubscribed");
        assert!(seen.starts_with("POST /leave?id=7 HTTP/1.1"), "{seen}");
        assert!(
            seen.to_ascii_lowercase()
                .contains("content-type: application/x-www-form-urlencoded"),
            "{seen}"
        );
        assert!(seen.ends_with("\r\n\r\nList-Unsubscribe=One-Click"));
    }

    #[test]
    fn any_other_answer_is_a_failure() {
        for status in ["302 Found", "404 Not Found", "500 Internal Server Error"] {
            let (result, _) = request_answered_with(status);
            let error = result.expect_err(status).to_string();
            assert!(error.contains(status), "{error}");
        }
    }
}
