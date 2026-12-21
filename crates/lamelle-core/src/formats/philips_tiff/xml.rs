//! The XML description of a Philips TIFF (DICOM-like attributes): lookups and properties.

use crate::formats::properties::Properties;

pub(super) fn attr<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    n.children()
        .find(|c| c.has_tag_name("Attribute") && c.attribute("Name") == Some(name))
}

/// The DataObjects of an `Array` attribute.
pub(super) fn array_items<'a>(
    n: roxmltree::Node<'a, 'a>,
) -> impl Iterator<Item = roxmltree::Node<'a, 'a>> {
    n.children()
        .filter(|c| c.has_tag_name("Array"))
        .flat_map(|a| a.children().filter(|c| c.has_tag_name("DataObject")))
}

pub(super) fn image_of_type<'a>(
    root: roxmltree::Node<'a, 'a>,
    typ: &str,
) -> Option<roxmltree::Node<'a, 'a>> {
    let scanned = attr(root, "PIM_DP_SCANNED_IMAGES")?;
    array_items(scanned).find(|o| attr(*o, "PIM_DP_IMAGE_TYPE").and_then(|a| a.text()) == Some(typ))
}

pub(super) fn add_attrs(node: roxmltree::Node, prefix: &str, props: &mut Properties) {
    add_attrs_at(node, prefix, props, 0);
}

/// Real headers nest two or three levels; a crafted one could recurse until the stack ends.
const MAX_NESTING: u32 = 8;

fn add_attrs_at(node: roxmltree::Node, prefix: &str, props: &mut Properties, depth: u32) {
    if depth > MAX_NESTING {
        return;
    }
    for a in node.children().filter(|c| c.has_tag_name("Attribute")) {
        let Some(name) = a.attribute("Name") else {
            continue;
        };
        if name == "PIM_DP_SCANNED_IMAGES" {
            if let Some(wsi) = array_items(a)
                .find(|o| attr(*o, "PIM_DP_IMAGE_TYPE").and_then(|t| t.text()) == Some("WSI"))
            {
                add_attrs_at(wsi, prefix, props, depth + 1);
            }
        } else if name == "PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE" {
            for (i, o) in array_items(a).enumerate() {
                add_attrs_at(o, &format!("{prefix}.{name}[{i}]"), props, depth + 1);
            }
        } else if !a.children().any(|c| c.is_element()) {
            props.insert(
                format!("{prefix}.{name}"),
                a.text().unwrap_or("").to_string(),
            );
        }
    }
}

/// "row column" spacing in mm, quoted or not: exactly two words, each a finite positive number
/// (a size; OpenSlide also refuses other words, but takes 0 and negative values).
pub(super) fn spacing(s: &str) -> Option<(f64, f64)> {
    let num = |p: &str| {
        p.trim_matches('"')
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let mut words = s.split_whitespace();
    let (row, col) = (words.next()?, words.next()?);
    if words.next().is_some() {
        return None;
    }
    Some((num(col)?, num(row)?))
}

/// `...-levels=40,...` in the derivation description: first value when it looks like a power.
pub(super) fn objective(d: &str) -> Option<u32> {
    for item in d.split('-') {
        let (k, v) = item.split_once('=').unwrap_or((item, ""));
        if k == "sourceFilename" {
            return None;
        }
        if k == "levels" {
            return v
                .split(',')
                .next()?
                .parse()
                .ok()
                .filter(|p| (1..=200).contains(p));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// "row column" in mm: (column, row) back, exactly two words, each a finite positive
    /// number (OpenSlide parses each of exactly two words; a spacing becomes level sizes and
    /// `openslide.mpp-*`).
    #[rstest]
    #[case::quoted("\"0.0005\" \"0.00025\"", Some((0.00025, 0.0005)))]
    #[case::plain("0.00025 0.00025", Some((0.00025, 0.00025)))]
    #[case::tabs_and_newlines("1e-3\t\n2e-3", Some((0.002, 0.001)))]
    #[case::one("0.00025", None)]
    #[case::three("1 2 3", None)]
    #[case::empty("", None)]
    #[case::quotes_only("\"\" \"\"", None)]
    #[case::word_between("0.1 junk 0.2", None)]
    #[case::word_after("0.1 0.2 mm", None)]
    #[case::zero("0 0", None)]
    #[case::negative("-0.00025 -0.00025", None)]
    #[case::nan("nan nan", None)]
    #[case::infinite("inf 0.00025", None)]
    #[case::overflow("1e400 1", None)]
    fn spacings(#[case] s: &str, #[case] want: Option<(f64, f64)>) {
        assert_eq!(spacing(s), want);
    }

    #[rstest]
    #[case::first_level("PHILIPS UFS V1.1.1.2-levels=40,20,10-x=y", Some(40))]
    #[case::alone("levels=40", Some(40))]
    #[case::bounds_low("levels=1", Some(1))]
    #[case::bounds_high("levels=200", Some(200))]
    #[case::zero("levels=0", None)]
    #[case::too_high("levels=201", None)]
    #[case::empty("levels=", None)]
    #[case::not_a_number("levels=abc,20", None)]
    #[case::fraction("levels=40.5", None)]
    #[case::plus("a-levels=+40", Some(40))]
    #[case::negative_split("levels=-40", None)]
    #[case::after_source_filename("sourceFilename=x-levels=40", None)]
    #[case::before_source_filename("levels=40-sourceFilename=x", Some(40))]
    #[case::no_levels("PHILIPS UFS V1.1.1.2", None)]
    #[case::nothing("", None)]
    #[case::key_with_space(" levels=40", None)]
    fn objectives(#[case] d: &str, #[case] want: Option<u32>) {
        assert_eq!(objective(d), want);
    }

    const XML: &str = r#"<DataObject ObjectType="DPUfsImport">
  <Attribute Name="DICOM_MANUFACTURER">PHILIPS</Attribute>
  <Attribute Name="PIM_DP_SCANNED_IMAGES">
    <Array>
      <DataObject ObjectType="DPScannedImage">
        <Attribute Name="PIM_DP_IMAGE_TYPE">LABELIMAGE</Attribute>
        <Attribute Name="PIM_DP_IMAGE_DATA">abc</Attribute>
      </DataObject>
      <DataObject ObjectType="DPScannedImage">
        <Attribute Name="PIM_DP_IMAGE_TYPE">WSI</Attribute>
        <Attribute Name="DICOM_PIXEL_SPACING">"0.00025" "0.00025"</Attribute>
        <Attribute Name="PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE">
          <Array>
            <DataObject><Attribute Name="DICOM_PIXEL_SPACING">"0.00025" "0.00025"</Attribute></DataObject>
            <DataObject><Attribute Name="DICOM_PIXEL_SPACING">"0.0005" "0.0005"</Attribute></DataObject>
          </Array>
        </Attribute>
      </DataObject>
    </Array>
  </Attribute>
  <Attribute Name="NESTED"><Child/></Attribute>
  <Attribute>no name</Attribute>
  <Attribute Name="EMPTY"></Attribute>
  <Other Name="NOT_AN_ATTRIBUTE">x</Other>
</DataObject>"#;

    #[test]
    fn lookups_and_properties() {
        let doc = roxmltree::Document::parse(XML).unwrap();
        let root = doc.root_element();
        let wsi = image_of_type(root, "WSI").unwrap();
        assert_eq!(
            attr(wsi, "PIM_DP_IMAGE_TYPE").and_then(|a| a.text()),
            Some("WSI")
        );
        let label = image_of_type(root, "LABELIMAGE").unwrap();
        assert_eq!(
            attr(label, "PIM_DP_IMAGE_DATA").and_then(|a| a.text()),
            Some("abc")
        );
        assert!(image_of_type(root, "MACROIMAGE").is_none());
        assert!(
            image_of_type(wsi, "WSI").is_none(),
            "no scanned images below"
        );
        assert!(attr(root, "NOT_AN_ATTRIBUTE").is_none());
        let seq = attr(wsi, "PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE").unwrap();
        assert_eq!(array_items(seq).count(), 2);
        assert_eq!(array_items(root).count(), 0);

        let mut props = Properties::new();
        add_attrs(root, "philips", &mut props);
        let got: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("philips.DICOM_MANUFACTURER", "PHILIPS"),
                ("philips.DICOM_PIXEL_SPACING", "\"0.00025\" \"0.00025\""),
                ("philips.EMPTY", ""),
                (
                    "philips.PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE[0].DICOM_PIXEL_SPACING",
                    "\"0.00025\" \"0.00025\""
                ),
                (
                    "philips.PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE[1].DICOM_PIXEL_SPACING",
                    "\"0.0005\" \"0.0005\""
                ),
                ("philips.PIM_DP_IMAGE_TYPE", "WSI"),
            ]
        );
    }

    /// Sequences nested in sequences: properties down to `MAX_NESTING` levels only.
    #[test]
    fn nested_sequences_stop() {
        let mut xml = String::from("<DataObject>");
        for _ in 0..12 {
            xml.push_str(
                "<Attribute Name=\"X\">v</Attribute>\
                 <Attribute Name=\"PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE\"><Array><DataObject>",
            );
        }
        for _ in 0..12 {
            xml.push_str("</DataObject></Array></Attribute>");
        }
        xml.push_str("</DataObject>");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let mut props = Properties::new();
        add_attrs(doc.root_element(), "p", &mut props);
        // depths 0 to 8
        assert_eq!(props.len(), 9);
        let deepest = props.keys().max_by_key(|k| k.len()).unwrap();
        assert_eq!(deepest.matches("[0]").count(), 8);
    }
}
