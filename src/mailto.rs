//! `mailto:` URLs (RFC 6068).

/// What a `mailto:` URL asks to be written, and to whom.
///
/// Fields other than these are left out, as is right for a link anyone can
/// make up: it does not get to attach files or set arbitrary headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mailto {
    pub(crate) to: Vec<String>,
    pub(crate) cc: Vec<String>,
    pub(crate) bcc: Vec<String>,
    pub(crate) subject: String,
    pub(crate) body: String,
}

impl Mailto {
    /// `None` if `url` is not a `mailto:` URL.
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (scheme, rest) = url.trim().split_once(':')?;
        if !scheme.eq_ignore_ascii_case("mailto") {
            return None;
        }
        let rest = rest.split('#').next().unwrap_or_default();
        let (recipients, fields) = rest.split_once('?').unwrap_or((rest, ""));

        let mut mail = Self {
            to: addresses(recipients),
            ..Self::default()
        };
        for field in fields.split('&') {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            match percent_decode(name).to_ascii_lowercase().as_str() {
                "to" => mail.to.extend(addresses(value)),
                "cc" => mail.cc.extend(addresses(value)),
                "bcc" => mail.bcc.extend(addresses(value)),
                "subject" => mail.subject = single_line(&percent_decode(value)),
                "body" => {
                    mail.body = percent_decode(value)
                        .replace("\r\n", "\n")
                        .chars()
                        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                        .collect();
                }
                _ => {}
            }
        }
        Some(mail)
    }
}

/// The addresses in an encoded list.  Only the commas that are not encoded are
/// between them.
fn addresses(list: &str) -> Vec<String> {
    list.split(',')
        .map(|address| single_line(&percent_decode(address)))
        .filter(|address| !address.is_empty())
        .collect()
}

fn single_line(text: &str) -> String {
    text.trim()
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// `text` with every `%41` replaced by the byte it stands for.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mailto_url_is_taken_apart() {
        let mail = Mailto::parse(
            "MAILTO:ada@example.com,bob%2Bnews@example.com?To=carol@example.com&cc=dan@example.com\
             &bcc=eve@example.com&subject=Gr%C3%BC%C3%9Fe+1&body=One%0D%0ATwo%26",
        )
        .expect("a mailto URL");
        assert_eq!(
            mail,
            Mailto {
                to: [
                    "ada@example.com",
                    "bob+news@example.com",
                    "carol@example.com"
                ]
                .map(str::to_string)
                .to_vec(),
                cc: vec!["dan@example.com".to_string()],
                bcc: vec!["eve@example.com".to_string()],
                // `+` is not a space here.
                subject: "Grüße+1".to_string(),
                body: "One\nTwo&".to_string(),
            }
        );
    }

    #[test]
    fn a_mailto_url_attaches_nothing_and_adds_no_headers() {
        let mail = Mailto::parse(
            "mailto:?attach=/etc/passwd&attachment=x&X-Odd=1&subject=a%0D%0ABcc:%20x&body=%1B[31m",
        )
        .expect("a mailto URL");
        assert_eq!(
            mail,
            Mailto {
                subject: "a  Bcc: x".to_string(),
                body: "[31m".to_string(),
                ..Mailto::default()
            }
        );
    }

    #[test]
    fn other_urls_are_none_of_its_business() {
        for url in ["https://example.com", "ada@example.com", "", "mail to:x"] {
            assert_eq!(Mailto::parse(url), None, "{url}");
        }
    }

    #[test]
    fn percent_signs_that_encode_nothing_stay() {
        for (text, decoded) in [
            ("100%", "100%"),
            ("%4", "%4"),
            ("%zz%41", "%zzA"),
            ("%+1", "%+1"),
            ("%ä", "%ä"),
            ("a%20b", "a b"),
            ("%41", "A"),
        ] {
            assert_eq!(percent_decode(text), decoded);
        }
    }
}
