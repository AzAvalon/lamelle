//! The `Argos.Scan.Metadata` XML of tag 65000: detection and the `argos.*` properties.

use crate::{
    core::{error::Result, limits::Limits},
    formats::{
        properties::{MAX_NAME_BYTES, Nested, Properties},
        xml::parse_xml,
    },
};

const ROOT: &str = "Argos.Scan.Metadata";

/// The `argos.*` properties of the metadata, `None` when the text is not ARGOS metadata (the root
/// element must be `Argos.Scan.Metadata`). The text ends at its first NUL, as a C string.
///
/// # Errors
///
/// The properties would take more than [`Limits::tag_bytes`].
pub(super) fn properties(xml: &str, limits: &Limits) -> Result<Option<Properties>> {
    let xml = xml.split('\0').next().unwrap_or("");
    if !xml.contains(ROOT) {
        return Ok(None);
    }
    let Ok(doc) = parse_xml(xml, "ARGOS metadata") else {
        return Ok(None);
    };
    let root = doc.root_element();
    if root.tag_name().name() != ROOT {
        return Ok(None);
    }
    let mut props = Nested::new(limits);
    add_children(root, "argos", &mut props)?;
    Ok(Some(props.into_properties()))
}

/// As OpenSlide: `prefix.Name` for every element without attributes whose only child is text,
/// at any depth (`argos.ScanArea.X1`); elements with attributes (focus points) are skipped, as
/// are those named past [`MAX_NAME_BYTES`].
fn add_children(node: roxmltree::Node, prefix: &str, props: &mut Nested) -> Result<()> {
    for child in node.children().filter(|c| c.is_element()) {
        let name = child.tag_name().name();
        let path = format!("{prefix}.{name}");
        if path.len() > MAX_NAME_BYTES {
            continue;
        }
        add_children(child, &path, props)?;
        let mut kids = child.children();
        if let (Some(text), None) = (kids.next(), kids.next())
            && text.is_text()
            && child.attributes().next().is_none()
        {
            props.insert(prefix, name, text.text().unwrap_or(""))?;
        }
    }
    Ok(())
}

/// An integer as OpenSlide parses one: leading spaces and a sign allowed, nothing after.
pub(super) fn parse_int(s: &str) -> Option<i64> {
    s.trim_start().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ByteSize;
    use rstest::rstest;

    fn read(xml: &str) -> Option<Properties> {
        properties(xml, &Limits::DEFAULT).unwrap()
    }

    #[test]
    fn nested_text_elements_only() {
        let p = read(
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
        assert!(read(xml).is_none());
    }

    /// The root in a namespace, CDATA text, duplicate names (the last kept), empty and
    /// whitespace text.
    #[test]
    fn root_namespaces_cdata_and_duplicates() {
        let p = read(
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

    /// The names above a property are repeated in it: a long one over many short ones makes no
    /// more than `tag_bytes` of them.
    #[test]
    fn the_names_made_are_bounded() {
        let long = "a".repeat(1000);
        let many: String = (0..5000).map(|i| format!("<b{i}>1</b{i}>")).collect();
        let xml = format!("<Argos.Scan.Metadata><{long}>{many}</{long}></Argos.Scan.Metadata>");
        assert_eq!(read(&xml).unwrap().len(), 5000);
        let limits = Limits {
            tag_bytes: ByteSize::mib(4),
            ..Limits::DEFAULT
        };
        let e = properties(&xml, &limits).unwrap_err();
        assert!(e.to_string().contains("tag_bytes"), "{e}");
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
