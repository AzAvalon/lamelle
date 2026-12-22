//! The `Argos.Scan.Metadata` XML of tag 65000: detection and the `argos.*` properties.

use crate::formats::{
    properties::{MAX_NAME_BYTES, Properties},
    xml::parse_xml,
};

const ROOT: &str = "Argos.Scan.Metadata";

/// Real metadata nests three levels; roxmltree parses recursively, so a crafted document
/// nested deeper is refused before parsing (and the properties stop at this depth too).
const MAX_NESTING: u32 = 16;
/// Elements read at most (the samples hold a few hundred, mostly focus points).
const MAX_NODES: u32 = 1 << 20;

/// The `argos.*` properties of the metadata, `None` when the text is not ARGOS metadata (the root
/// element must be `Argos.Scan.Metadata`). The text ends at its first NUL, as a C string.
pub(super) fn properties(xml: &str) -> Option<Properties> {
    let xml = xml.split('\0').next().unwrap_or("");
    if !xml.contains(ROOT) {
        return None;
    }
    let opts = roxmltree::ParsingOptions {
        nodes_limit: MAX_NODES,
        ..Default::default()
    };
    let doc = parse_xml(xml, "ARGOS metadata", MAX_NESTING, opts).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != ROOT {
        return None;
    }
    let mut props = Properties::new();
    add_children(root, "argos", &mut props, 0);
    Some(props)
}

/// As OpenSlide: `prefix.Name` for every element without attributes whose only child is text,
/// at any depth (`argos.ScanArea.X1`); elements with attributes (focus points) are skipped, as
/// are those named past [`MAX_NAME_BYTES`].
fn add_children(node: roxmltree::Node, prefix: &str, props: &mut Properties, depth: u32) {
    if depth > MAX_NESTING {
        return;
    }
    for child in node.children().filter(|c| c.is_element()) {
        let name = child.tag_name().name();
        if prefix.len() + 1 + name.len() > MAX_NAME_BYTES {
            continue;
        }
        let key = format!("{prefix}.{name}");
        add_children(child, &key, props, depth + 1);
        let mut kids = child.children();
        if let (Some(text), None) = (kids.next(), kids.next())
            && text.is_text()
            && child.attributes().next().is_none()
        {
            props.insert(key, text.text().unwrap_or("").to_string());
        }
    }
}

/// An integer as OpenSlide parses one: leading spaces and a sign allowed, nothing after.
pub(super) fn parse_int(s: &str) -> Option<i64> {
    s.trim_start().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn nested_text_elements_only() {
        let p = properties(
            "<Argos.Scan.Metadata><ObjectiveMagnification>20</ObjectiveMagnification>\
             <ScanArea><X1>0.15</X1><Y1>0.15</Y1></ScanArea><Empty/>\
             <FocusPoints><Position X=\"1\" Y=\"2\" Z=\"3\" /></FocusPoints>\
             <Attr a=\"1\">x</Attr><MinZ>-2</MinZ></Argos.Scan.Metadata>\0garbage",
        )
        .unwrap();
        let keys: Vec<&str> = p.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "argos.MinZ",
                "argos.ObjectiveMagnification",
                "argos.ScanArea.X1",
                "argos.ScanArea.Y1"
            ]
        );
        assert_eq!(p["argos.ScanArea.X1"], "0.15");
    }

    #[rstest]
    #[case::other_root("<OME/>")]
    #[case::nested_root("<Other><Argos.Scan.Metadata/></Other>")]
    #[case::unclosed("<Argos.Scan.Metadata>")]
    #[case::empty("")]
    #[case::nul_first("\0<Argos.Scan.Metadata/>")]
    #[case::longer_root_name("<Argos.Scan.MetadataX/>")]
    #[case::root_name_in_text("<Other>Argos.Scan.Metadata</Other>")]
    #[case::cut_by_nul("<Argos.Scan.Metadata>\0</Argos.Scan.Metadata>")]
    fn other_xml_refused(#[case] xml: &str) {
        assert!(properties(xml).is_none());
    }

    /// The root in a namespace, CDATA text, duplicate names (the last kept), empty and
    /// whitespace text.
    #[test]
    fn root_namespaces_cdata_and_duplicates() {
        let p = properties(
            "<n:Argos.Scan.Metadata xmlns:n=\"urn:x\"><A><![CDATA[1 < 2]]></A><B>1</B><B>2</B>\
             <C> </C><D></D><E>x<!--c--></E></n:Argos.Scan.Metadata>",
        )
        .unwrap();
        let got: Vec<(&str, &str)> = p.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            [("argos.A", "1 < 2"), ("argos.B", "2"), ("argos.C", " ")]
        );
    }

    /// Names are repeated in every property under them: past [`MAX_NAME_BYTES`], none is made.
    #[test]
    fn properties_of_long_names_are_left_out() {
        let read = |n: usize| {
            let long = "a".repeat(n);
            properties(&format!(
                "<Argos.Scan.Metadata><{long}><B>1</B><C>2</C></{long}><D>3</D></Argos.Scan.Metadata>"
            ))
            .unwrap()
        };
        // "argos." and ".B" around the name
        assert_eq!(read(MAX_NAME_BYTES - 8).len(), 3);
        let p = read(MAX_NAME_BYTES - 7);
        assert_eq!(p.keys().collect::<Vec<_>>(), ["argos.D"]);
        assert_eq!(read(100_000).len(), 1);
    }

    #[test]
    fn deep_nesting_bounded() {
        let mut xml = String::from("<Argos.Scan.Metadata>");
        for _ in 0..10_000 {
            xml.push_str("<a>");
        }
        for _ in 0..10_000 {
            xml.push_str("</a>");
        }
        xml.push_str("</Argos.Scan.Metadata>");
        // roxmltree recurses per element: refused before parsing
        assert!(properties(&xml).is_none());
        // 16 deep, root included: read, the deepest key 15 names long
        let xml = format!(
            "<Argos.Scan.Metadata>{}v{}</Argos.Scan.Metadata>",
            "<a>".repeat(15),
            "</a>".repeat(15)
        );
        let p = properties(&xml).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[&format!("argos{}", ".a".repeat(15))], "v");
        let xml = format!(
            "<Argos.Scan.Metadata>{}v{}</Argos.Scan.Metadata>",
            "<a>".repeat(16),
            "</a>".repeat(16)
        );
        assert!(properties(&xml).is_none());
    }

    #[rstest]
    #[case(" -3", Some(-3))]
    #[case("+20", Some(20))]
    #[case("\t\n 7", Some(7))]
    #[case("0", Some(0))]
    #[case("-0", Some(0))]
    #[case("9223372036854775807", Some(i64::MAX))]
    #[case("-9223372036854775808", Some(i64::MIN))]
    #[case("9223372036854775808", None)]
    #[case("20x", None)]
    #[case("20 ", None)]
    #[case("", None)]
    #[case("   ", None)]
    #[case("+", None)]
    #[case("--1", None)]
    #[case("1.0", None)]
    #[case("0x10", None)]
    #[case("\u{2212}3", None)]
    #[case("\u{0663}", None)]
    fn integers(#[case] s: &str, #[case] want: Option<i64>) {
        assert_eq!(parse_int(s), want);
    }
}
