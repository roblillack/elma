//! Addresses of messages and folders in a provider's web interface.

use anyhow::{Result, bail};

/// The names an address can have in braces.
const NAMES: [&str; 5] = ["message_id", "email_id", "thread_id", "folder", "folder_id"];

/// An address with names in braces where something is to be filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebAddress(String);

impl WebAddress {
    /// Check that `template` is the address of a web page, and that there is
    /// something to put in for all it asks for.
    pub fn parse(template: &str) -> Result<Self> {
        if !template.starts_with("https://") && !template.starts_with("http://") {
            bail!("\"{template}\" does not begin with https://");
        }
        let mut rest = template;
        while let Some((_, after)) = rest.split_once('{') {
            let Some((name, after)) = after.split_once('}') else {
                bail!("\"{template}\" has a {{ without a }}");
            };
            if !NAMES.contains(&name) {
                bail!(
                    "\"{template}\" asks for {{{name}}}, which is none of {}",
                    NAMES.join(", ")
                );
            }
            rest = after;
        }
        Ok(Self(template.to_string()))
    }

    /// Put `values` in for their names.  None if one that is asked for is
    /// missing.
    pub(crate) fn fill(&self, values: &[(&str, Option<&str>)]) -> Option<String> {
        let mut filled = String::new();
        let mut rest = self.0.as_str();
        while let Some((before, after)) = rest.split_once('{') {
            let (name, after) = after.split_once('}')?;
            let (_, value) = values.iter().find(|(known, _)| *known == name)?;
            filled.push_str(before);
            // The folders a folder is in stay apart.
            let parts: Vec<_> = value.as_ref()?.split('/').map(percent_encode).collect();
            filled.push_str(&parts.join(if name == "folder" { "/" } else { "%2F" }));
            rest = after;
        }
        Some(filled + rest)
    }
}

/// `text` with all but letters, digits and `-._~` replaced by `%41` and such.
pub(crate) fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'-' | b'.' | b'_' | b'~' => char::from(byte).to_string(),
            _ if byte.is_ascii_alphanumeric() => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_filled_in() {
        let address = WebAddress::parse("https://example.com/{folder}/{message_id}?x").unwrap();
        assert_eq!(
            address.fill(&[
                ("message_id", Some("a+b/c@example.com")),
                ("folder", Some("Jobs/Q & A")),
            ]),
            Some("https://example.com/Jobs/Q%20%26%20A/a%2Bb%2Fc%40example.com?x".to_string())
        );
        assert_eq!(
            address.fill(&[("message_id", None), ("folder", Some("Jobs"))]),
            None
        );
    }

    #[test]
    fn only_web_pages_with_known_names_are_addresses() {
        for wrong in [
            "file:///etc/{folder}",
            "https://example.com/{subject}",
            "https://example.com/{folder",
        ] {
            assert!(WebAddress::parse(wrong).is_err(), "{wrong}");
        }
    }
}
