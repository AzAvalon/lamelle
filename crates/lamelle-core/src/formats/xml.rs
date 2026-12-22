//! XML shared by the readers whose metadata is XML parsed with roxmltree: a nesting-depth check
//! made before parsing, since roxmltree parses recursively (a crafted document nested thousands
//! deep would exhaust the stack). Every document read from a file is parsed by [`parse_xml`].

use roxmltree::{Document, ParsingOptions};

use crate::core::error::{CorruptKind, Result, corrupt};

/// Nesting allowed by the readers without a limit of their own: the real files nest 11 deep at
/// most (iSyntax headers), Philips TIFF 8, OME-TIFF and Leica 6, BIF 5.
pub(crate) const MAX_XML_NESTING: u32 = 64;

/// Most nodes of a document: the real ones hold up to about 24 000 (BIF EncodeInfo). Each
/// takes tens of bytes: a 256 MiB iSyntax header of empty elements would otherwise take
/// gigabytes.
pub(crate) const MAX_XML_NODES: u32 = 1 << 22;

/// Most attributes of one element: the real ones have a dozen. roxmltree does not count them as
/// nodes, and checks each against the element's others for duplicates: quadratic, 100 000
/// attributes in one tag of a 1 MB document are 5 x 10^9 comparisons.
pub(crate) const MAX_XML_ATTRIBUTES: u32 = 1024;

/// Most namespace prefixes an element sees, its ancestors' and its own (the default namespace
/// counts as one): the real files declare three or four, all on the root. roxmltree copies every
/// prefix in scope to each element that declares one, and compares each with those copied
/// before: quadratic in the prefixes in scope, for every such element.
const MAX_XML_NAMESPACES: usize = 32;

/// What [`shallow`] refuses.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Nesting,
    Attributes,
    Namespaces,
}

/// `xml` parsed with `opts` (at most [`MAX_XML_NODES`] nodes, fewer when `opts` says so) once
/// [`shallow`] has checked that it nests at most `max_nesting` deep, with at most
/// [`MAX_XML_ATTRIBUTES`] attributes an element and [`MAX_XML_NAMESPACES`] namespaces in scope;
/// errors are corrupt-file errors starting `what: `.
pub(crate) fn parse_xml<'i>(
    xml: &'i str,
    what: &str,
    max_nesting: u32,
    opts: ParsingOptions<'i>,
) -> Result<Document<'i>> {
    match shallow(xml, max_nesting) {
        Ok(()) => {}
        Err(Refused::Nesting) => {
            return Err(corrupt(
                CorruptKind::Other,
                format!("{what}: nested deeper than {max_nesting}"),
            ));
        }
        Err(Refused::Attributes) => {
            return Err(corrupt(
                CorruptKind::Other,
                format!("{what}: more than {MAX_XML_ATTRIBUTES} attributes in an element"),
            ));
        }
        Err(Refused::Namespaces) => {
            return Err(corrupt(
                CorruptKind::Other,
                format!("{what}: more than {MAX_XML_NAMESPACES} namespaces in an element"),
            ));
        }
    }
    Document::parse_with_options(xml, limited(opts))
        .map_err(|e| corrupt(CorruptKind::Other, format!("{what}: {e}")))
}

/// `opts` with at most [`MAX_XML_NODES`] nodes.
fn limited(opts: ParsingOptions<'_>) -> ParsingOptions<'_> {
    ParsingOptions {
        nodes_limit: opts.nodes_limit.min(MAX_XML_NODES),
        ..opts
    }
}

/// The prefix a namespace declaration binds (`""` for the default namespace), from the bytes
/// before the `=` of an attribute; `None` for any other attribute.
fn declared_prefix(before: &[u8]) -> Option<&[u8]> {
    let before = before.trim_ascii_end();
    let start = before
        .iter()
        .rposition(|&c| c.is_ascii_whitespace() || matches!(c, b'"' | b'\'' | b'='))
        .map_or(0, |i| i + 1);
    match before[start..].strip_prefix(b"xmlns")? {
        [] => Some(b""),
        [b':', prefix @ ..] => Some(prefix),
        _ => None,
    }
}

/// Whether elements nest at most `max` deep, have at most [`MAX_XML_ATTRIBUTES`] attributes
/// (an `=` outside quoted values) and see at most [`MAX_XML_NAMESPACES`] namespace prefixes,
/// from the markup alone: quoted attribute values, comments, CDATA and processing instructions
/// skipped, so that none can hide a level.
fn shallow(xml: &str, max: u32) -> Result<(), Refused> {
    let b = xml.as_bytes();
    let skip_to = |from: usize, end: &[u8]| {
        memchr::memmem::find(&b[from..], end).map_or(b.len(), |i| from + i + end.len())
    };
    let (mut i, mut depth) = (0, 0u32);
    // the prefixes in scope, each once, with the depth of the element that declares it
    let mut prefixes: Vec<(u32, &[u8])> = Vec::new();
    while let Some(lt) = memchr::memchr(b'<', &b[i..]) {
        i += lt;
        let rest = &b[i..];
        if rest.starts_with(b"<!--") {
            i = skip_to(i + 4, b"-->");
        } else if rest.starts_with(b"<![CDATA[") {
            i = skip_to(i + 9, b"]]>");
        } else if rest.starts_with(b"<?") {
            i = skip_to(i + 2, b"?>");
        } else if rest.starts_with(b"</") {
            depth = depth.saturating_sub(1);
            i = skip_to(i + 2, b">");
        } else if rest.starts_with(b"<!") {
            // a declaration: DOCTYPE, refused by the parser
            i = skip_to(i + 2, b">");
        } else {
            // a start tag: to its end, past quoted values; `/>` closes it at once
            depth += 1;
            if depth > max {
                return Err(Refused::Nesting);
            }
            // the declarations of the elements closed since: only those of ancestors remain
            while prefixes.pop_if(|&mut (d, _)| d >= depth).is_some() {}
            let (mut j, mut quote, mut attributes) = (i + 1, None, 0u32);
            while j < b.len() {
                match (quote, b[j]) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), _) => {}
                    (None, c @ (b'"' | b'\'')) => quote = Some(c),
                    (None, b'>') => break,
                    (None, b'=') => {
                        attributes += 1;
                        if attributes > MAX_XML_ATTRIBUTES {
                            return Err(Refused::Attributes);
                        }
                        if let Some(prefix) = declared_prefix(&b[i + 1..j])
                            && !prefixes.iter().any(|&(_, p)| p == prefix)
                        {
                            if prefixes.len() == MAX_XML_NAMESPACES {
                                return Err(Refused::Namespaces);
                            }
                            prefixes.push((depth, prefix));
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if j > i + 1 && b[j - 1] == b'/' && quote.is_none() {
                depth -= 1;
            }
            i = j + 1;
        }
        if i >= b.len() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn ok(xml: &str, max: u32) -> bool {
        shallow(xml, max).is_ok()
    }

    fn nest(n: usize, open: &str, close: &str) -> String {
        open.repeat(n) + &close.repeat(n)
    }

    /// Depth read from the markup alone, against a limit of 16.
    #[rstest]
    #[case::at_the_limit(nest(16, "<a>", "</a>"), true)]
    #[case::one_over(nest(17, "<a>", "</a>"), false)]
    // self-closing tags and quoted `>` or `/>` do not nest
    #[case::self_closing_quoted("<p x=\"/>\" y='>'/>".repeat(100), true)]
    #[case::quoted_self_closing_does_not_close(nest(17, "<a x=\"/>\">", "</a>"), false)]
    // closing tags hidden in comments, CDATA or instructions do not count
    #[case::hidden_closings(nest(17, "<a><!--</a>--><![CDATA[</a>]]><?p </a>?>", "</a>"), false)]
    // opening tags hidden in them do not count either
    #[case::hidden_openings(format!("<r>{}</r>", "<!--<a>--><![CDATA[<a>]]><?p <a>?><!DOCTYPE <a>".repeat(100)), true)]
    // unterminated markup
    #[case::unterminated_value("<a x=\"1".to_string(), true)]
    #[case::unterminated_comment("<!--".to_string(), true)]
    #[case::lone_lt("<".to_string(), true)]
    #[case::empty(String::new(), true)]
    // siblings do not add up
    #[case::siblings(format!("<r>{}</r>", "<a><b/></a>".repeat(1000)), true)]
    // extra closing tags do not buy depth for what follows
    #[case::extra_closings(format!("{}{}", "</x>".repeat(50), nest(17, "<a>", "</a>")), false)]
    // a quote of the other kind inside a value
    #[case::other_quote_in_value(nest(17, "<a x='\"'>", "</a>"), false)]
    #[case::other_quote_in_value_ok(nest(16, "<a x='\"' y=\"'\">", "</a>"), true)]
    // whitespace before the end of a self-closing tag
    #[case::self_closing_with_space(format!("<r>{}</r>", "<b x='1' />".repeat(100)), true)]
    fn depth_from_markup(#[case] xml: String, #[case] ok_16: bool) {
        assert_eq!(ok(&xml, 16), ok_16);
    }

    /// Errors name what was parsed.
    #[rstest]
    #[case::nesting(nest(3, "<a>", "</a>"), 2, "SCN XML: nested deeper than 2")]
    #[case::syntax("<a></b>".to_string(), 8, "SCN XML: ")]
    #[case::empty(String::new(), 8, "SCN XML: ")]
    #[case::two_roots("<a/><b/>".to_string(), 8, "SCN XML: ")]
    fn parse_errors_name_the_document(#[case] xml: String, #[case] max: u32, #[case] msg: &str) {
        let e = parse_xml(&xml, "SCN XML", max, ParsingOptions::default()).unwrap_err();
        assert!(e.to_string().contains(msg), "{e}");
        assert!(matches!(e, crate::core::error::Error::Corrupt(_)), "{e:?}");
    }

    /// Documents of millions of nodes are refused, whatever limit the caller set; DTDs are
    /// refused (their entities could hide nesting from [`shallow`]).
    #[test]
    fn node_counts_and_dtds_refused() {
        let opts = |nodes_limit| ParsingOptions {
            nodes_limit,
            ..Default::default()
        };
        assert_eq!(limited(opts(u32::MAX)).nodes_limit, MAX_XML_NODES);
        assert_eq!(limited(opts(10)).nodes_limit, 10);
        let wide = format!("<a>{}</a>", "<b/>".repeat(100));
        let err = parse_xml(&wide, "test", MAX_XML_NESTING, opts(10)).unwrap_err();
        assert!(err.to_string().contains("nodes limit"), "{err}");
        let dtd = "<!DOCTYPE a [<!ENTITY e \"<b><b></b></b>\">]><a>&e;</a>";
        assert!(parse_xml(dtd, "test", MAX_XML_NESTING, Default::default()).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "too slow under Miri (large inputs)")]
    fn elements_with_thousands_of_attributes_refused_before_parsing() {
        let tag = |n: usize| {
            let a: String = (0..n).map(|i| format!(" a{i}=\"x=y\"")).collect();
            format!("<r><e{a}/></r>")
        };
        assert!(parse_xml(&tag(1024), "test", MAX_XML_NESTING, Default::default()).is_ok());
        let err = parse_xml(&tag(1025), "test", MAX_XML_NESTING, Default::default()).unwrap_err();
        assert!(err.to_string().contains("1024 attributes"), "{err}");
        // `=` in text, values and comments is not an attribute
        let text = format!("<r a='{0}'>{0}<!--{0}--></r>", "=".repeat(5000));
        assert!(ok(&text, 16));
    }

    /// Prefixes are counted once each, in the scope of one element: the same declaration
    /// repeated on nested elements, and other ones on siblings, do not add up.
    #[rstest]
    #[case::at_the_limit(format!("<r{}/>", declarations(0..32)), true)]
    #[case::one_over(format!("<r{}/>", declarations(0..33)), false)]
    #[case::the_default_counts(format!("<r xmlns = 'u'{}/>", declarations(0..32)), false)]
    #[case::inherited(format!("<r{}><a><b{}/></a></r>", declarations(0..20), declarations(20..33)), false)]
    #[case::repeated_down(nest(16, &format!("<a{}>", declarations(0..32)), "</a>"), true)]
    #[case::siblings((0..100).map(|i| format!("<a{}></a><b{}/>", declarations(i..i + 32), declarations(i..i + 32))).collect::<String>(), true)]
    #[case::closed_before(format!("<r><a{}></a><b{}/></r>", declarations(0..32), declarations(32..64)), true)]
    #[case::other_attributes(format!("<r{}/>", (0..100).map(|i| format!(" xmlnsx{i}='' a:xmlns{i}='' b{i}=' xmlns:c=1'")).collect::<String>()), true)]
    fn namespaces_from_markup(#[case] xml: String, #[case] ok_16: bool) {
        assert_eq!(ok(&xml, 16), ok_16);
    }

    fn declarations(prefixes: std::ops::Range<u32>) -> String {
        prefixes.map(|i| format!(" xmlns:n{i}=\"u\"")).collect()
    }

    /// A thousand namespaces on the root, then an element declaring one more: refused before
    /// the parser copies them for each such element.
    #[test]
    fn many_namespaces_refused_before_parsing() {
        let xml = format!(
            "<r{}>{}</r>",
            declarations(0..1000),
            "<a xmlns:x='v'/>".repeat(4)
        );
        let err = parse_xml(&xml, "test", MAX_XML_NESTING, Default::default()).unwrap_err();
        assert!(err.to_string().contains("more than 32 namespaces"), "{err}");
    }

    #[test]
    fn deep_documents_refused_before_parsing() {
        let deep = "<a>".repeat(10_000) + &"</a>".repeat(10_000);
        let err = parse_xml(&deep, "test", MAX_XML_NESTING, ParsingOptions::default()).unwrap_err();
        assert!(err.to_string().contains("nested deeper than 64"), "{err}");
        let ok = "<a>".repeat(64) + &"</a>".repeat(64);
        assert!(parse_xml(&ok, "test", MAX_XML_NESTING, ParsingOptions::default()).is_ok());
    }
}
