//! The metadata XML: the `zeiss.*` properties, named as OpenSlide names them, and the values
//! opening needs (image size, scene count, pixel size, objective, barcode).

use std::collections::HashMap;

use crate::{
    core::{
        cursor::wide,
        error::{Limit, Result, bail},
        limits::Limits,
    },
    formats::{
        properties::{MAX_NAME_BYTES, Properties, fmt_f64},
        xml::parse_xml,
    },
};

/// Zeiss metadata nests about 20 deep (19 in the OpenSlide samples); roxmltree parses
/// recursively, so deeper documents are refused before parsing.
const MAX_NESTING: u32 = 64;
/// Elements read at most (the samples hold about 10,000).
const MAX_NODES: u32 = 1 << 21;

/// The parts of `/ImageDocument/Metadata` OpenSlide turns into properties.
const SECTIONS: [&str; 4] = [
    "AttachmentInfos",
    "DisplaySetting",
    "Information",
    "Scaling",
];

/// What opening needs from the metadata, with the properties.
pub(super) struct Metadata {
    pub(super) props: Properties,
    pub(super) width: u64,
    pub(super) height: u64,
    pub(super) scenes: u64,
}

/// The metadata of `xml`. Its properties, names and values, take at most [`Limits::tag_bytes`]: a
/// name repeats those of the elements above it, so a small document of deep ones could hold a
/// hundred times its size (the samples hold 1 MB at most).
pub(super) fn parse(xml: &str, limits: &Limits) -> Result<Metadata> {
    let opts = roxmltree::ParsingOptions {
        nodes_limit: MAX_NODES,
        ..Default::default()
    };
    let doc = parse_xml(xml, "CZI metadata", MAX_NESTING, opts)?;
    let root = doc.root_element();
    let metadata = (root.tag_name().name() == "ImageDocument")
        .then(|| child(root, "Metadata"))
        .flatten();
    let mut props = Properties::new();
    let mut bytes = 0;
    if let Some(m) = metadata {
        for s in SECTIONS {
            if let Some(n) = child(m, s) {
                let mut path = vec!["zeiss".to_string()];
                add(n, &mut path, &mut props, &mut bytes, limits)?;
            }
        }
    }

    let int = |k: &str| {
        props
            .get(k)
            .and_then(|v| v.trim_start().parse::<i64>().ok())
    };
    let (Some(w), Some(h)) = (
        int("zeiss.Information.Image.SizeX"),
        int("zeiss.Information.Image.SizeY"),
    ) else {
        bail!(Inconsistent, "CZI: no image size in the metadata");
    };
    // extracted images (a SlidePreview) have no SizeS
    let scenes = match props.get("zeiss.Information.Image.SizeS") {
        Some(_) => int("zeiss.Information.Image.SizeS").unwrap_or(-1),
        None => 1,
    };
    if !(1..=1 << 31).contains(&w)
        || !(1..=1 << 31).contains(&h)
        || !(1..=1 << 20).contains(&scenes)
    {
        bail!(
            OutOfRange,
            "CZI: image of {w}x{h} pixels in {scenes} scenes"
        );
    }

    // metres per pixel to µm
    for (src, dst) in [
        ("zeiss.Scaling.Items.X.Value", "openslide.mpp-x"),
        ("zeiss.Scaling.Items.Y.Value", "openslide.mpp-y"),
    ] {
        if let Some(v) = props.get(src).and_then(|v| parse_f64(v)) {
            props.insert(dst.into(), fmt_f64(v * 1e6));
        }
    }
    if let Some(id) = props.get("zeiss.Information.Image.ObjectiveSettings.ObjectiveRef.Id") {
        let key = format!("zeiss.Information.Instrument.Objectives.{id}.NominalMagnification");
        if let Some(v) = props.get(&key).and_then(|v| parse_f64(v)) {
            props.insert("openslide.objective-power".into(), fmt_f64(v));
        }
    }
    // the first barcode, whatever the rules above kept
    let barcode = metadata
        .and_then(|m| child(m, "AttachmentInfos"))
        .into_iter()
        .flat_map(|a| a.children().filter(|c| c.has_tag_name("AttachmentInfo")))
        .filter_map(|a| path(a, &["Label", "Barcodes"]))
        .flat_map(|b| b.children().filter(|c| c.has_tag_name("Barcode")))
        .find_map(|b| child(b, "Content").and_then(|c| c.text()));
    if let Some(b) = barcode {
        props.insert("openslide.barcode".into(), b.to_string());
    }
    Ok(Metadata {
        props,
        // all three positive (checked above)
        width: w.unsigned_abs(),
        height: h.unsigned_abs(),
        scenes: scenes.unsigned_abs(),
    })
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn path<'a, 'i>(n: roxmltree::Node<'a, 'i>, names: &[&str]) -> Option<roxmltree::Node<'a, 'i>> {
    names.iter().try_fold(n, |n, name| child(n, name))
}

/// A number as OpenSlide parses one (`g_ascii_strtod`, the whole string, not NaN).
fn parse_f64(s: &str) -> Option<f64> {
    s.trim_start().parse::<f64>().ok().filter(|v| !v.is_nan())
}

/// The name of an element in a property: its tag, or for a member of a list (`Scenes.Scene`,
/// `Items.Distance`) its `Id` or `Name` attribute; `None` for a member without either.
fn name(parent: &str, n: roxmltree::Node) -> Option<String> {
    let tag = n.tag_name().name();
    let member = parent.strip_suffix('s') == Some(tag) || (parent == "Items" && tag == "Distance");
    if member {
        n.attribute("Id")
            .or_else(|| n.attribute("Name"))
            .map(str::to_string)
    } else {
        Some(tag.to_string())
    }
}

/// Text OpenSlide keeps: anything but spaces, tabs and line breaks.
fn blank(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
}

/// OpenSlide's walk: `path.Attribute` for each attribute, `path` for the element's text, then
/// the child elements, except those whose name is shared by a sibling (they would overwrite
/// each other) and list members without an identifier. A property named past
/// [`MAX_NAME_BYTES`] is left out, and an element whose path is, with all it holds. `bytes` counts
/// the names and values made, a value set twice counted twice.
fn add(
    n: roxmltree::Node,
    path: &mut Vec<String>,
    props: &mut Properties,
    bytes: &mut u64,
    limits: &Limits,
) -> Result<()> {
    // the document passed the nesting check: this is at most MAX_NESTING deep
    let Some(own) = name(path.last().map_or("", String::as_str), n) else {
        return Ok(());
    };
    let above = path.iter().map(|p| p.len() + 1).sum::<usize>();
    if above + own.len() > MAX_NAME_BYTES {
        return Ok(());
    }
    path.push(own);
    let joined = path.join(".");
    for a in n.attributes() {
        if !blank(a.value()) && joined.len() + 1 + a.name().len() <= MAX_NAME_BYTES {
            *bytes += wide(joined.len() + 1 + a.name().len() + a.value().len());
            limits.within(Limit::TagBytes, *bytes)?;
            props.insert(format!("{joined}.{}", a.name()), a.value().to_string());
        }
    }
    let parent = path.last().cloned().unwrap_or_default();
    let names: Vec<Option<String>> = n
        .children()
        .map(|c| c.is_element().then(|| name(&parent, c)).flatten())
        .collect();
    // how many siblings share each name, counted once (a million siblings must not compare
    // with each other)
    let mut count: HashMap<&str, u32> = HashMap::new();
    for cn in names.iter().flatten() {
        *count.entry(cn).or_default() += 1;
    }
    for (c, cn) in n.children().zip(&names) {
        if c.is_text() {
            let t = c.text().unwrap_or("");
            if !blank(t) {
                *bytes += wide(joined.len() + t.len());
                limits.within(Limit::TagBytes, *bytes)?;
                props.insert(joined.clone(), t.to_string());
            }
        } else if let Some(cn) = cn
            && count[cn.as_str()] == 1
        {
            add(c, path, props, bytes, limits)?;
        }
    }
    path.pop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{error::Error, size::ByteSize};

    /// The metadata of `xml` under the default limits.
    fn parsed(xml: &str) -> Result<Metadata> {
        parse(xml, &Limits::DEFAULT)
    }

    const DOC: &str = r#"<ImageDocument><Metadata>
      <Information>
        <Image><SizeX>100</SizeX><SizeY> 50</SizeY><SizeS>2</SizeS>
          <ObjectiveSettings><ObjectiveRef Id="Objective:1"/></ObjectiveSettings>
          <Dimensions><Channels><Channel Id="Channel:0" Name="TL"><Color>#FFFFFF</Color></Channel>
            <Channel><Color>x</Color></Channel></Channels></Dimensions>
          <Dup>1</Dup><Dup>2</Dup>
        </Image>
        <Instrument><Objectives><Objective Id="Objective:1" Name="Plan-Apochromat">
          <NominalMagnification>20</NominalMagnification></Objective></Objectives></Instrument>
      </Information>
      <Scaling><Items><Distance Id="X"><Value>2.5E-07</Value></Distance>
        <Distance Id="Y"><Value>2.5E-07</Value></Distance></Items></Scaling>
      <AttachmentInfos><AttachmentInfo Name="Label"><Label><Barcodes>
        <Barcode><Content>AB12</Content></Barcode><Barcode><Content>CD</Content></Barcode>
      </Barcodes></Label></AttachmentInfo></AttachmentInfos>
      <Experiment><Ignored>1</Ignored></Experiment>
    </Metadata></ImageDocument>"#;

    /// The names above a property are repeated in it: past [`MAX_NAME_BYTES`], from a tag or
    /// from the identifier of a list member, none is made.
    #[test]
    fn properties_of_long_names_are_left_out() {
        let long = "n".repeat(100_000);
        let xml = DOC.replace(
            "</Information>",
            &format!(
                "<{long}><A>1</A><B b=\"2\"/></{long}><Users><User Id=\"{long}\"><C>3</C></User></Users>\
                 <Kept {long}=\"4\">5</Kept></Information>"
            ),
        );
        let (short, m) = (parsed(DOC).unwrap().props, parsed(&xml).unwrap().props);
        assert_eq!(m.len(), short.len() + 1);
        assert_eq!(m["zeiss.Information.Kept"], "5");
        assert!(m.keys().all(|k| k.len() <= MAX_NAME_BYTES));
    }

    #[test]
    fn properties_as_openslide() {
        let m = parsed(DOC).unwrap();
        let p = &m.props;
        assert_eq!((m.width, m.height, m.scenes), (100, 50, 2));
        assert_eq!(p["zeiss.Information.Image.SizeY"], " 50");
        assert_eq!(
            p["zeiss.Information.Image.Dimensions.Channels.Channel:0.Color"],
            "#FFFFFF"
        );
        assert_eq!(
            p["zeiss.Information.Image.Dimensions.Channels.Channel:0.Name"],
            "TL"
        );
        assert_eq!(
            p["zeiss.Information.Image.ObjectiveSettings.ObjectiveRef.Id"],
            "Objective:1"
        );
        assert_eq!(p["zeiss.Scaling.Items.X.Value"], "2.5E-07");
        assert_eq!(p["openslide.mpp-x"], "0.25");
        assert_eq!(p["openslide.objective-power"], "20");
        assert_eq!(p["openslide.barcode"], "AB12");
        // AttachmentInfo with a Name is a list member named by it
        assert_eq!(p["zeiss.AttachmentInfos.Label.Name"], "Label");
        // duplicates, members without an identifier, other sections: no property
        assert!(
            !p.keys()
                .any(|k| k.contains("Dup") || k.contains("Ignored") || k.contains("Barcode"))
        );
        assert!(!p.values().any(|v| v == "x"));
    }

    #[test]
    fn sizes_required_and_bounded() {
        assert_eq!(
            parsed("<ImageDocument/>").err().unwrap().to_string(),
            "corrupt file: CZI: no image size in the metadata"
        );
        let doc = |x: &str, s: &str| {
            format!(
                "<ImageDocument><Metadata><Information><Image><SizeX>{x}</SizeX><SizeY>8</SizeY>{s}</Image></Information></Metadata></ImageDocument>"
            )
        };
        assert_eq!(parsed(&doc("8", "")).unwrap().scenes, 1);
        assert_eq!(
            parsed(&doc("0", "")).err().unwrap().to_string(),
            "corrupt file: CZI: image of 0x8 pixels in 1 scenes"
        );
        assert_eq!(
            parsed(&doc("8x", "")).err().unwrap().to_string(),
            "corrupt file: CZI: no image size in the metadata"
        );
        assert_eq!(
            parsed(&doc("8", "<SizeS>-1</SizeS>"))
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: CZI: image of 8x8 pixels in -1 scenes"
        );
        assert_eq!(
            parsed(&doc("8", "<SizeS>99999999</SizeS>"))
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: CZI: image of 8x8 pixels in 99999999 scenes"
        );
        assert_eq!(
            parsed("<ImageDocument").err().unwrap().to_string(),
            "corrupt file: CZI metadata: the document does not have a root node"
        );
    }

    /// Many siblings of one name are counted once: 300 000 of them compared with each other
    /// would take minutes.
    #[test]
    fn duplicate_siblings_counted_once() {
        let xml = format!(
            "<ImageDocument><Metadata><Information><Image><SizeX>8</SizeX><SizeY>8</SizeY>\
             {}<One>1</One></Image></Information></Metadata></ImageDocument>",
            "<Dup>1</Dup>".repeat(300_000)
        );
        let t = std::time::Instant::now();
        let m = parsed(&xml).unwrap();
        assert!(t.elapsed().as_secs() < 30);
        assert_eq!(m.props["zeiss.Information.Image.One"], "1");
        assert!(!m.props.keys().any(|k| k.contains("Dup")));
    }

    /// 5,000 elements of a few bytes under a path of 900: their names, 4.5 MB from a document of
    /// 60 KB, pass a `tag_bytes` of 1 MiB. Under 8 MiB the document reads.
    #[test]
    fn the_names_and_values_kept_are_bounded() {
        let elements: String = (0..5000).map(|i| format!("<e{i}>1</e{i}>")).collect();
        let deep = "n".repeat(900);
        let xml = DOC.replace(
            "</Information>",
            &format!("<{deep}>{elements}</{deep}></Information>"),
        );
        assert!(xml.len() < 100_000);
        let under = |max| Limits {
            tag_bytes: max,
            ..Limits::DEFAULT
        };
        let kept = parsed(DOC).unwrap().props.len() + 5000;
        assert_eq!(
            parse(&xml, &under(ByteSize::mib(8))).unwrap().props.len(),
            kept
        );
        assert!(matches!(
            parse(&xml, &under(ByteSize::mib(1))),
            Err(Error::LimitExceeded {
                limit: Limit::TagBytes,
                ..
            })
        ));
        // one attribute's name and value: 1 MiB of value alone
        let xml = DOC.replace(
            "<Dup>1</Dup>",
            &format!("<Long v=\"{}\"/>", "v".repeat(1 << 20)),
        );
        assert!(parse(&xml, &under(ByteSize::mib(1))).is_err());
    }

    #[test]
    fn deep_nesting_refused() {
        let xml = format!(
            "<ImageDocument>{}{}</ImageDocument>",
            "<a>".repeat(10_000),
            "</a>".repeat(10_000)
        );
        let err = parsed(&xml).err().unwrap();
        assert!(err.to_string().contains("nested deeper than"), "{err}");
    }
}
