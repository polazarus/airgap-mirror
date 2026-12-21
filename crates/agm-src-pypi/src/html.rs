//! The simple API in HTML (PEP 503, PEP 592, PEP 629, PEP 714, PEP 792),
//! as `pypi.org` writes it (`docs/refs/pypi.md` §2).

use crate::simple::{MetadataFile, ProjectStatus, SimpleFile, SimplePage, Yanked};
use crate::{Error, api_minor, checked_sha256, non_empty};

/// The comment `pypi.org` ends a page with: `<!--SERIAL 42267252-->`.
const SERIAL: &str = "<!--SERIAL ";

/// Parse a PEP 503 HTML simple page.
///
/// Every anchor with an `href` is a file: its text the filename, the URL's
/// `#sha256=` fragment its hash, `data-requires-python`, `data-yanked` (an
/// empty value is a yank without a reason) and `data-core-metadata`, or
/// `data-dist-info-metadata` without it (`true` or `sha256=<hex>`).
/// `<meta name="pypi:repository-version">` gives the API version, 1.0
/// when absent; `pypi:project-status` and `pypi:project-status-reason`
/// the status; a final `<!--SERIAL n-->` the serial. Attribute values and
/// anchor texts have their character references decoded. Everything else
/// is skipped; HTML gives no name, versions or sizes.
///
/// # Errors
/// Returns [`Error::Html`] for an unterminated tag or anchor or an unknown
/// character reference, [`Error::MissingField`] for an anchor without
/// text, and [`Error::Field`] for an empty `href`, a bad hash or a bad API
/// version.
pub fn parse_simple_html(text: &str) -> Result<SimplePage, Error> {
    let mut page = SimplePage {
        name: None,
        api_minor: 0,
        last_serial: serial(text),
        status: None,
        versions: Vec::new(),
        files: Vec::new(),
    };
    let mut status: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut cursor = 0;
    while let Some((offset, name)) = find_tag(&text[cursor..]) {
        let start = cursor + offset;
        // Every offset below comes from matched ASCII bytes, so each is a
        // character boundary.
        let tag = &text[start..];
        let Some(end) = find_tag_end(tag) else {
            return Err(Error::Html {
                at: start,
                what: "unterminated tag",
            });
        };
        let attributes = attributes(&tag[1 + name.len()..end], start)?;
        cursor = start + end + 1;
        if name == "meta" {
            let content = value(&attributes, "content").unwrap_or_default();
            match value(&attributes, "name") {
                Some("pypi:repository-version") => {
                    page.api_minor = api_minor(content, "pypi:repository-version")?;
                }
                Some("pypi:project-status") => status = Some(content.to_string()),
                Some("pypi:project-status-reason") => reason = Some(content.to_string()),
                _ => {}
            }
            continue;
        }
        let after = &text[cursor..];
        let Some(close) = find_close_anchor(after) else {
            return Err(Error::Html {
                at: start,
                what: "no </a> closes the anchor",
            });
        };
        // `</a` is three bytes.
        cursor += close + 3;
        if value(&attributes, "href").is_some() {
            let label = decode(after[..close].trim(), start)?;
            page.files.push(file(&label, &attributes)?);
        }
    }
    if status.is_some() || reason.is_some() {
        page.status = Some(ProjectStatus {
            status: status.unwrap_or_else(|| "active".to_string()),
            reason,
        });
    }
    Ok(page)
}

/// The value of the attribute `name`, if the tag has it.
fn value<'a>(attributes: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// One file from an anchor: its text and its attributes.
fn file(label: &str, attributes: &[(String, String)]) -> Result<SimpleFile, Error> {
    let href = value(attributes, "href").unwrap_or_default();
    let (url, fragment) = href.split_once('#').unwrap_or((href, ""));
    if label.is_empty() {
        return Err(Error::missing("filename"));
    }
    let sha256 = fragment
        .split('&')
        .find_map(|part| part.strip_prefix("sha256="))
        .map(|hash| checked_sha256(hash, "sha256"))
        .transpose()?;
    let yanked = match value(attributes, "data-yanked") {
        None => Yanked::No,
        Some("") => Yanked::Yes(None),
        Some(reason) => Yanked::Yes(Some(reason.to_string())),
    };
    let metadata = value(attributes, "data-core-metadata")
        .or_else(|| value(attributes, "data-dist-info-metadata"));
    let metadata = match metadata {
        None => MetadataFile::Absent,
        Some("true") => MetadataFile::Present(None),
        Some(other) => match other.strip_prefix("sha256=") {
            Some(hash) => MetadataFile::Present(Some(checked_sha256(hash, "data-core-metadata")?)),
            // Another hash is no hash this crate reads.
            None if other.contains('=') => MetadataFile::Present(None),
            None => {
                return Err(Error::wrong(
                    "data-core-metadata",
                    "expected true or <hash>=<hex>",
                ));
            }
        },
    };
    Ok(SimpleFile {
        filename: label.to_string(),
        url: non_empty(url, "url")?,
        sha256,
        requires_python: value(attributes, "data-requires-python").map(str::to_string),
        size: None,
        upload_time: None,
        yanked,
        metadata,
    })
}

/// The serial of the comment that ends a `pypi.org` page.
fn serial(text: &str) -> Option<u64> {
    let start = text.rfind(SERIAL)? + SERIAL.len();
    let end = text[start..].find("-->")?;
    text[start..start + end].trim().parse().ok()
}

/// The next `<a` or `<meta` tag in `text`: its offset and lowercase name.
/// A name is case-insensitive and ends with whitespace, `/` or `>`:
/// `<abbr` is no anchor.
fn find_tag(text: &str) -> Option<(usize, &'static str)> {
    let bytes = text.as_bytes();
    let ends = |index: usize| {
        bytes
            .get(index)
            .is_some_and(|next| next.is_ascii_whitespace() || *next == b'>' || *next == b'/')
    };
    (0..bytes.len()).find_map(|index| {
        if bytes[index] != b'<' {
            return None;
        }
        for name in ["a", "meta"] {
            let end = index + 1 + name.len();
            if bytes
                .get(index + 1..end)
                .is_some_and(|got| got.eq_ignore_ascii_case(name.as_bytes()))
                && ends(end)
            {
                return Some((index, name));
            }
        }
        None
    })
}

/// The byte offset of the `>` that ends the tag starting at `text[0]`.
/// A `>` inside a quoted attribute value does not end the tag.
fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (index, byte) in text.bytes().enumerate() {
        if quote.is_some_and(|open| byte == open) {
            quote = None;
        } else if quote.is_none() && (byte == b'"' || byte == b'\'') {
            quote = Some(byte);
        } else if quote.is_none() && byte == b'>' {
            return Some(index);
        }
    }
    None
}

/// The byte offset of the next `</a` in `text`, in any case.
fn find_close_anchor(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    (0..bytes.len()).position(|index| {
        bytes[index] == b'<'
            && bytes.get(index + 1) == Some(&b'/')
            && bytes
                .get(index + 2)
                .is_some_and(|next| next.eq_ignore_ascii_case(&b'a'))
    })
}

/// The attributes of a tag, its name excluded, names in lowercase and
/// values decoded. A value may be quoted with `"` or `'`, or not at all;
/// an attribute without `=` has an empty value. The tag-end scan balances
/// the quotes, so a quoted value always reaches its closing quote.
fn attributes(text: &str, at: usize) -> Result<Vec<(String, String)>, Error> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut out = Vec::new();
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() || bytes[index] == b'/' {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'=' {
            index += 1;
        }
        let name = text[start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            out.push((name, String::new()));
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let raw = if let Some(&quote @ (b'"' | b'\'')) = bytes.get(index) {
            let start = index + 1;
            index = start;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
            let raw = &text[start..index];
            // The closing quote is not part of the value.
            index += 1;
            raw
        } else {
            let start = index;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            &text[start..index]
        };
        out.push((name, decode(raw, at)?));
    }
    Ok(out)
}

/// `text` with its character references decoded: the five XML names and
/// numeric references. Another name is refused rather than guessed.
fn decode(text: &str, at: usize) -> Result<String, Error> {
    let unknown = Error::Html {
        at,
        what: "unknown character reference",
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            return Err(unknown);
        };
        let name = &after[..semi];
        let character = match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = if let Some(hex) =
                    name.strip_prefix("#x").or_else(|| name.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    name.strip_prefix('#')
                        .and_then(|decimal| decimal.parse().ok())
                };
                match number.and_then(char::from_u32) {
                    Some(character) => character,
                    None => return Err(unknown),
                }
            }
        };
        out.push(character);
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use agm_core::store::Hash;

    use super::*;

    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    #[test]
    fn anchors_give_their_attributes_decoded() {
        let text = format!(
            concat!(
                "<!DOCTYPE html>\n<html><head>",
                "<meta name=\"pypi:repository-version\" content=\"1.4\">\n",
                "<meta name=\"pypi:project-status\" content=\"archived\">",
                "<META NAME='pypi:project-status-reason' CONTENT='moved &amp; kept'></head><body>\n",
                "<a href=\"https://files.pythonhosted.org/packages/aa/demo-1.0.tar.gz#sha256={sha}\"",
                " data-requires-python=\"&gt;=3.8\" data-yanked=\"\">demo-1.0.tar.gz</a><br />\n",
                "<a data-yanked='bad &#39;build&#x27;' href='https://files.pythonhosted.org/packages/bb/demo-1.0-py3-none-any.whl'",
                " data-dist-info-metadata=\"true\" data-core-metadata=\"sha256={meta}\">",
                "demo-1.0-py3-none-any.whl</a>\n",
                "<a data-gone=\"yes\">no href</a><abbr>no anchor</abbr>\n",
                "</body></html>\n<!--SERIAL 42-->"
            ),
            sha = hash("demo"),
            meta = hash("meta"),
        );
        let page = parse_simple_html(&text).expect("the page parses");
        assert_eq!(page.api_minor, 4);
        assert_eq!(page.last_serial, Some(42));
        assert_eq!(
            page.status,
            Some(ProjectStatus {
                status: "archived".to_string(),
                reason: Some("moved & kept".to_string())
            })
        );
        assert_eq!(page.files.len(), 2);
        let [sdist, wheel] = &page.files[..] else {
            unreachable!()
        };
        assert_eq!(
            sdist.url,
            "https://files.pythonhosted.org/packages/aa/demo-1.0.tar.gz"
        );
        assert_eq!(sdist.sha256, Some(hash("demo")));
        assert_eq!(sdist.requires_python.as_deref(), Some(">=3.8"));
        assert_eq!(sdist.yanked, Yanked::Yes(None));
        assert_eq!(sdist.metadata, MetadataFile::Absent);
        assert_eq!(wheel.sha256, None);
        assert_eq!(wheel.yanked, Yanked::Yes(Some("bad 'build'".to_string())));
        assert_eq!(wheel.metadata, MetadataFile::Present(Some(hash("meta"))));
    }

    #[test]
    fn a_page_may_be_empty_and_of_api_1_0() {
        let page = parse_simple_html("<html><body></body></html>").expect("the page parses");
        assert_eq!(
            (page.api_minor, page.files.len(), page.status),
            (0, 0, None)
        );
    }

    #[test]
    fn bad_anchors_are_refused() {
        for bad in [hash("a").to_uppercase(), "z".repeat(64), "abc".to_string()] {
            let text = format!("<a href=\"https://f.example/a.tar.gz#sha256={bad}\">a.tar.gz</a>");
            assert!(
                matches!(parse_simple_html(&text), Err(Error::Field { field, .. }) if field == "sha256"),
                "{bad}"
            );
        }
        assert!(matches!(
            parse_simple_html("<a href=\"\">a.tar.gz</a>"),
            Err(Error::Field { field, .. }) if field == "url"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a.tar.gz\"></a>"),
            Err(Error::MissingField { field }) if field == "filename"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a.tar.gz\" data-core-metadata=\"yes\">a</a>"),
            Err(Error::Field { field, .. }) if field == "data-core-metadata"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a&nbsp;.tar.gz\">a</a>"),
            Err(Error::Html { what, .. }) if what == "unknown character reference"
        ));
        assert!(matches!(
            parse_simple_html("<meta name=\"pypi:repository-version\" content=\"2.0\">"),
            Err(Error::Field { .. })
        ));
    }

    #[test]
    fn unterminated_tags_are_refused() {
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a.tar.gz\""),
            Err(Error::Html { what, .. }) if what == "unterminated tag"
        ));
        // A quote that a later `>` sits in runs to the end of the
        // document, so no `>` ends the tag.
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a.tar.gz>a.tar.gz</a>"),
            Err(Error::Html { what, .. }) if what == "unterminated tag"
        ));
        assert!(matches!(
            parse_simple_html("<a href=\"https://f.example/a.tar.gz\">a.tar.gz"),
            Err(Error::Html { what, .. }) if what == "no </a> closes the anchor"
        ));
    }
}
