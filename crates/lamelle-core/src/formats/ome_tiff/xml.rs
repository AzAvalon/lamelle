//! The OME-XML of an OME-TIFF: its images, where their planes are, their pixel sizes and
//! objectives.

use crate::{
    core::{error::Result, limits::Limits},
    formats::{
        properties::{Nested, Properties, fmt_f64},
        xml::parse_xml,
    },
};

/// Images read from the XML; a file with more is cut there (plates hold thousands of fields).
const MAX_IMAGES: usize = 1024;
/// Images and channels whose attributes become properties.
const MAX_PROPERTY_IMAGES: usize = 64;
const MAX_PROPERTY_CHANNELS: usize = 16;

/// The OME-XML document, the parts the reader uses.
pub(crate) struct Ome {
    pub creator: Option<String>,
    pub uuid: Option<String>,
    pub images: Vec<OmeImage>,
    /// (ID, NominalMagnification) of every objective of every instrument.
    objectives: Vec<(String, Option<f64>)>,
}

pub(crate) struct OmeImage {
    pub name: String,
    /// Pixel type: `uint8`, `uint16`, `float`...
    pub pixel_type: String,
    pub size_x: u64,
    pub size_y: u64,
    pub size_c: u64,
    pub size_z: u64,
    pub size_t: u64,
    /// Samples per pixel of the first channel (3 for RGB, 1 for one fluorescence channel); those
    /// of the TIFF directory when the XML does not say.
    pub samples_per_pixel: u64,
    /// Main directory of the first plane.
    pub ifd: u64,
    /// The first plane is in another file (multi-file OME-TIFF).
    pub external: bool,
    pub mpp_x: Option<f64>,
    pub mpp_y: Option<f64>,
    objective: Option<String>,
    attributes: Vec<(String, String)>,
    pixels_attributes: Vec<(String, String)>,
    channel_attributes: Vec<Vec<(String, String)>>,
}

impl OmeImage {
    /// TIFF directories its planes take: one per Z, T and channel group of samples.
    fn planes(&self) -> u64 {
        let groups = self.size_c / self.samples_per_pixel.max(1);
        self.size_z
            .saturating_mul(self.size_t)
            .saturating_mul(groups.max(1))
    }
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn int(n: roxmltree::Node, name: &str, default: u64) -> u64 {
    n.attribute(name)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn attributes(n: roxmltree::Node) -> Vec<(String, String)> {
    n.attributes()
        .map(|a| (a.name().to_string(), a.value().to_string()))
        .collect()
}

/// Micrometres per unit of an OME `UnitsLength` (default µm).
fn microns_per(unit: &str) -> Option<f64> {
    Some(match unit {
        "m" => 1e6,
        "cm" => 1e4,
        "mm" => 1e3,
        "µm" | "μm" | "um" => 1.0,
        "nm" => 1e-3,
        "pm" => 1e-6,
        "Å" => 1e-4,
        _ => return None,
    })
}

/// A physical pixel size in micrometres: positive and finite, in a known unit.
fn physical_size(pixels: roxmltree::Node, name: &str) -> Option<f64> {
    let v: f64 = pixels.attribute(name)?.trim().parse().ok()?;
    let unit = pixels
        .attribute(format!("{name}Unit").as_str())
        .unwrap_or("µm");
    let um = v * microns_per(unit.trim())?;
    (um > 0.0 && um.is_finite()).then_some(um)
}

/// The OME-XML of a first ImageDescription, `None` when it is not one. `directory_samples`: the
/// samples per pixel of a directory of the file, for the images whose channels do not say
/// (`SamplesPerPixel` is optional).
pub(crate) fn parse(desc: &str, directory_samples: impl Fn(u64) -> u64) -> Option<Ome> {
    if !desc.contains("<OME") {
        return None;
    }
    let doc = parse_xml(desc, "OME-XML").ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("OME") {
        return None;
    }
    let uuid = root.attribute("UUID").map(str::to_string);
    let mut objectives = Vec::new();
    for inst in root.children().filter(|c| c.has_tag_name("Instrument")) {
        for o in inst.children().filter(|c| c.has_tag_name("Objective")) {
            if let Some(id) = o.attribute("ID") {
                let mag = o
                    .attribute("NominalMagnification")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|m| *m > 0.0 && m.is_finite());
                objectives.push((id.to_string(), mag));
            }
        }
    }
    let mut images = Vec::new();
    // directory of the next plane when an image has no TiffData: planes follow each other
    let mut next_ifd = 0u64;
    for img in root.children().filter(|c| c.has_tag_name("Image")) {
        if images.len() == MAX_IMAGES {
            break;
        }
        let Some(pixels) = child(img, "Pixels") else {
            continue;
        };
        let channels: Vec<_> = pixels
            .children()
            .filter(|c| c.has_tag_name("Channel"))
            .collect();
        let (mut ifd, mut external) = (next_ifd, false);
        if let Some(td) = child(pixels, "TiffData") {
            ifd = int(td, "IFD", 0);
            let uuid_el = child(td, "UUID");
            let file_uuid = uuid_el.and_then(|u| u.text()).map(str::trim);
            external = match (file_uuid, uuid.as_deref()) {
                (Some(f), Some(own)) if !f.is_empty() => f != own,
                _ => false,
            };
        }
        let samples_per_pixel = match channels.first() {
            Some(c) if c.has_attribute("SamplesPerPixel") => int(*c, "SamplesPerPixel", 1),
            _ => directory_samples(ifd),
        };
        let image = OmeImage {
            name: img.attribute("Name").unwrap_or("").to_string(),
            pixel_type: pixels.attribute("Type").unwrap_or("").to_string(),
            size_x: int(pixels, "SizeX", 0),
            size_y: int(pixels, "SizeY", 0),
            size_c: int(pixels, "SizeC", 1),
            size_z: int(pixels, "SizeZ", 1),
            size_t: int(pixels, "SizeT", 1),
            samples_per_pixel,
            ifd,
            external,
            mpp_x: physical_size(pixels, "PhysicalSizeX"),
            mpp_y: physical_size(pixels, "PhysicalSizeY"),
            objective: child(img, "ObjectiveSettings")
                .and_then(|o| o.attribute("ID"))
                .map(str::to_string),
            attributes: attributes(img),
            pixels_attributes: attributes(pixels),
            channel_attributes: channels
                .iter()
                .take(MAX_PROPERTY_CHANNELS)
                .map(|c| attributes(*c))
                .collect(),
        };
        next_ifd = image.ifd.saturating_add(image.planes());
        images.push(image);
    }
    Some(Ome {
        creator: root.attribute("Creator").map(str::to_string),
        uuid,
        images,
        objectives,
    })
}

impl Ome {
    /// NominalMagnification of the image's objective, or of the only objective of the file.
    pub fn objective_power(&self, image: &OmeImage) -> Option<f64> {
        match &image.objective {
            Some(id) => self
                .objectives
                .iter()
                .find(|(o, _)| o == id)
                .and_then(|(_, m)| *m),
            None if self.objectives.len() == 1 => self.objectives[0].1,
            None => None,
        }
    }

    /// `ome.*` properties: the document's creator and UUID, the attributes of the images, their
    /// pixels and channels.
    ///
    /// # Errors
    ///
    /// They would take more than [`Limits::tag_bytes`].
    pub fn properties(&self, limits: &Limits) -> Result<Properties> {
        let mut props = Nested::new(limits);
        if let Some(c) = &self.creator {
            props.insert("ome", "Creator", c)?;
        }
        if let Some(u) = &self.uuid {
            props.insert("ome", "UUID", u)?;
        }
        for (i, img) in self.images.iter().take(MAX_PROPERTY_IMAGES).enumerate() {
            let image = format!("ome.image[{i}]");
            for (k, v) in &img.attributes {
                props.insert(&image, k, v)?;
            }
            let pixels = format!("{image}.Pixels");
            for (k, v) in &img.pixels_attributes {
                props.insert(&pixels, k, v)?;
            }
            for (c, attrs) in img.channel_attributes.iter().enumerate() {
                let channel = format!("{pixels}.Channel[{c}]");
                for (k, v) in attrs {
                    props.insert(&channel, k, v)?;
                }
            }
        }
        Ok(props.into_properties())
    }
}

/// `openslide.mpp-*` and `openslide.objective-power` of the main image.
pub(super) fn add_openslide_properties(ome: &Ome, image: &OmeImage, props: &mut Properties) {
    if let Some(v) = image.mpp_x {
        props.insert("openslide.mpp-x".into(), fmt_f64(v));
    }
    if let Some(v) = image.mpp_y {
        props.insert("openslide.mpp-y".into(), fmt_f64(v));
    }
    if let Some(p) = ome.objective_power(image) {
        props.insert("openslide.objective-power".into(), fmt_f64(p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<OME xmlns="http://www.openmicroscopy.org/Schemas/OME/2016-06" Creator="test" UUID="urn:uuid:a">
  <Instrument ID="Instrument:0">
    <Objective ID="Objective:0:0" NominalMagnification="1.25"/>
    <Objective ID="Objective:0:1" NominalMagnification="20.0"/>
  </Instrument>
  <Image ID="Image:0" Name="macro">
    <ObjectiveSettings ID="Objective:0:0"/>
    <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="100" SizeY="50" SizeC="3"
        SizeZ="1" SizeT="1" PhysicalSizeX="16" PhysicalSizeY="16">
      <Channel ID="Channel:0:0" SamplesPerPixel="3"/>
      <TiffData IFD="0" PlaneCount="1"><UUID FileName="x.ome.tiff">urn:uuid:a</UUID></TiffData>
    </Pixels>
  </Image>
  <Image ID="Image:1" Name="">
    <ObjectiveSettings ID="Objective:0:1"/>
    <Pixels ID="Pixels:1" DimensionOrder="XYCZT" Type="uint8" SizeX="1000" SizeY="800"
        SizeC="3" SizeZ="1" SizeT="1" PhysicalSizeX="500" PhysicalSizeXUnit="nm"
        PhysicalSizeY="0.0005" PhysicalSizeYUnit="mm">
      <Channel ID="Channel:1:0" SamplesPerPixel="3"/>
      <TiffData IFD="1"><UUID FileName="y.ome.tiff">urn:uuid:other</UUID></TiffData>
    </Pixels>
  </Image>
  <Image ID="Image:2">
    <Pixels ID="Pixels:2" DimensionOrder="XYZCT" Type="uint16" SizeX="10" SizeY="10" SizeC="4"
        SizeZ="2" SizeT="1" PhysicalSizeX="1" PhysicalSizeXUnit="parsec">
      <Channel ID="Channel:2:0" SamplesPerPixel="1"/>
    </Pixels>
  </Image>
  <Image ID="Image:3">
    <Pixels ID="Pixels:3" DimensionOrder="XYCZT" Type="uint8" SizeX="10" SizeY="10" SizeC="3"
        SizeZ="1" SizeT="1"><Channel ID="Channel:3:0" SamplesPerPixel="3"/></Pixels>
  </Image>
</OME>"#;

    #[test]
    fn images_planes_sizes_and_objectives() {
        let ome = parse(XML, |_| 1).expect("OME-XML");
        assert_eq!(ome.creator.as_deref(), Some("test"));
        let [macro_, main, stack, last] = &ome.images[..] else {
            panic!("4 images");
        };
        assert_eq!(macro_.name, "macro");
        assert_eq!((macro_.ifd, macro_.external), (0, false));
        assert_eq!(macro_.mpp_x, Some(16.0));
        assert_eq!(ome.objective_power(macro_), Some(1.25));
        assert_eq!(
            (main.size_x, main.size_y, main.samples_per_pixel),
            (1000, 800, 3)
        );
        assert_eq!((main.ifd, main.external), (1, true));
        assert_eq!(main.mpp_x, Some(0.5));
        assert!((main.mpp_y.unwrap() - 0.5).abs() < 1e-12);
        assert_eq!(ome.objective_power(main), Some(20.0));
        // no TiffData: planes follow the previous image's
        assert_eq!(stack.ifd, 2);
        assert_eq!(
            (stack.size_c, stack.size_z, stack.pixel_type.as_str()),
            (4, 2, "uint16")
        );
        assert_eq!(stack.mpp_x, None, "unknown unit");
        assert_eq!(last.ifd, 2 + 2 * 4);
        // two objectives, none named: no power
        assert_eq!(ome.objective_power(last), None);

        let props = ome.properties(&Limits::DEFAULT).unwrap();
        assert_eq!(props["ome.image[1].Pixels.PhysicalSizeXUnit"], "nm");
        assert_eq!(props["ome.image[0].Pixels.Channel[0].SamplesPerPixel"], "3");
        assert_eq!(props["ome.UUID"], "urn:uuid:a");
    }

    #[test]
    fn not_ome() {
        assert!(parse("Aperio Image Library", |_| 1).is_none());
        assert!(parse("<OME broken", |_| 1).is_none());
        assert!(parse("<Other><OME/></Other>", |_| 1).is_none());
        let empty = parse("<OME/>", |_| 1).expect("an empty OME document");
        assert!(empty.images.is_empty());
    }

    #[rstest]
    #[case("m", Some(1e6))]
    #[case("cm", Some(1e4))]
    #[case("mm", Some(1e3))]
    #[case("\u{b5}m", Some(1.0))]
    #[case("\u{3bc}m", Some(1.0))]
    #[case("um", Some(1.0))]
    #[case("nm", Some(1e-3))]
    #[case("pm", Some(1e-6))]
    #[case("\u{c5}", Some(1e-4))]
    #[case("UM", None)]
    #[case("", None)]
    #[case("pixel", None)]
    #[case("µm ", None)]
    fn units(#[case] unit: &str, #[case] um: Option<f64>) {
        assert_eq!(microns_per(unit), um);
    }

    /// An image of `pixels` attributes, parsed.
    fn image(pixels: &str) -> OmeImage {
        let xml = format!(
            "<OME><Image ID=\"Image:0\"><Pixels {pixels}><Channel SamplesPerPixel=\"3\"/></Pixels>\
             </Image></OME>"
        );
        parse(&xml, |_| 1).unwrap().images.remove(0)
    }

    /// Physical sizes in micrometres, positive and finite, units trimmed.
    #[rstest]
    #[case::default_unit("PhysicalSizeX=\"0.5\"", Some(0.5))]
    #[case::nm("PhysicalSizeX=\"500\" PhysicalSizeXUnit=\"nm\"", Some(0.5))]
    #[case::trimmed("PhysicalSizeX=\" 2 \" PhysicalSizeXUnit=\" mm \"", Some(2000.0))]
    #[case::negative("PhysicalSizeX=\"-1\"", None)]
    #[case::zero("PhysicalSizeX=\"0\"", None)]
    #[case::nan("PhysicalSizeX=\"NaN\"", None)]
    #[case::infinite("PhysicalSizeX=\"inf\"", None)]
    #[case::overflowing_text("PhysicalSizeX=\"1e400\"", None)]
    #[case::underflowing_text("PhysicalSizeX=\"1e-400\"", None)]
    #[case::overflowing_unit("PhysicalSizeX=\"1e303\" PhysicalSizeXUnit=\"m\"", None)]
    #[case::unknown_unit("PhysicalSizeX=\"1\" PhysicalSizeXUnit=\"parsec\"", None)]
    #[case::not_a_number("PhysicalSizeX=\"0,5\"", None)]
    #[case::absent("PhysicalSizeY=\"0.5\"", None)]
    fn physical_sizes(#[case] pixels: &str, #[case] want: Option<f64>) {
        assert_eq!(image(pixels).mpp_x, want);
    }

    /// Sizes as integers: trimmed, a sign allowed, anything else the default.
    #[rstest]
    #[case("SizeX=\" 7 \"", 7, 1)]
    #[case("SizeX=\"+5\"", 5, 1)]
    #[case("SizeX=\"-1\"", 0, 1)]
    #[case("SizeX=\"1e3\"", 0, 1)]
    #[case("SizeX=\"18446744073709551615\"", u64::MAX, 1)]
    #[case("SizeX=\"18446744073709551616\"", 0, 1)]
    #[case("SizeC=\"0\"", 0, 0)]
    #[case("SizeC=\"x\"", 0, 1)]
    fn integer_sizes(#[case] pixels: &str, #[case] x: u64, #[case] c: u64) {
        let i = image(pixels);
        assert_eq!((i.size_x, i.size_c), (x, c));
    }

    /// Directories an image takes, from its sizes: the next image without TiffData starts after.
    #[rstest]
    #[case::rgb(3, 3, 1, 1, 1)]
    #[case::four_channels_two_z(4, 1, 2, 1, 8)]
    #[case::no_samples(3, 0, 1, 1, 3)]
    #[case::no_channels(0, 3, 1, 1, 1)]
    #[case::fewer_channels_than_samples(2, 3, 1, 1, 1)]
    #[case::z_zero(3, 3, 0, 1, 0)]
    #[case::saturating(u64::MAX, 1, u64::MAX, 2, u64::MAX)]
    fn planes_of_images(
        #[case] c: u64,
        #[case] spp: u64,
        #[case] z: u64,
        #[case] t: u64,
        #[case] planes: u64,
    ) {
        let xml = format!(
            "<OME><Image><Pixels SizeC=\"{c}\" SizeZ=\"{z}\" SizeT=\"{t}\">\
             <Channel SamplesPerPixel=\"{spp}\"/></Pixels></Image>\
             <Image><Pixels/></Image></OME>"
        );
        let ome = parse(&xml, |_| 1).unwrap();
        assert_eq!(ome.images[0].planes(), planes);
        assert_eq!(ome.images[1].ifd, planes);
    }

    /// An image whose channels do not give `SamplesPerPixel`, or without channels, has the samples
    /// of its directory; the next image without TiffData starts after the planes they make.
    #[rstest]
    #[case::no_attribute("<Channel/>", 3, 1)]
    #[case::a_channel_a_sample("<Channel/><Channel/><Channel/>", 3, 1)]
    #[case::no_channel("", 3, 1)]
    #[case::said("<Channel SamplesPerPixel=\"1\"/>", 1, 3)]
    fn samples_the_xml_does_not_give_are_the_directorys(
        #[case] channels: &str,
        #[case] samples: u64,
        #[case] planes: u64,
    ) {
        let xml = format!(
            "<OME><Image><Pixels SizeC=\"3\">{channels}<TiffData IFD=\"5\"/></Pixels></Image>\
             <Image><Pixels/></Image></OME>"
        );
        let ome = parse(&xml, |ifd| if ifd == 5 { 3 } else { 1 }).unwrap();
        assert_eq!(ome.images[0].samples_per_pixel, samples);
        assert_eq!((ome.images[0].ifd, ome.images[1].ifd), (5, 5 + planes));
        assert_eq!(ome.images[1].samples_per_pixel, 1);
    }

    /// At most 1024 images are read; images without Pixels are not counted.
    #[test]
    fn images_cut_at_the_limit() {
        let xml = format!(
            "<OME><Image/>{}</OME>",
            "<Image><Pixels SizeX=\"1\"/></Image>".repeat(1100)
        );
        let ome = parse(&xml, |_| 1).unwrap();
        assert_eq!(ome.images.len(), 1024);
        assert_eq!(ome.images[1023].ifd, 1023);
    }

    /// Objectives: the one an image names, or the only one; magnifications positive and finite.
    #[rstest]
    #[case::only_one(
        "<Objective ID=\"O:0\" NominalMagnification=\" 20 \"/>",
        "",
        Some(20.0)
    )]
    #[case::named_missing(
        "<Objective ID=\"O:0\" NominalMagnification=\"20\"/>",
        "<ObjectiveSettings ID=\"O:9\"/>",
        None
    )]
    #[case::zero("<Objective ID=\"O:0\" NominalMagnification=\"0\"/>", "", None)]
    #[case::negative("<Objective ID=\"O:0\" NominalMagnification=\"-5\"/>", "", None)]
    #[case::infinite("<Objective ID=\"O:0\" NominalMagnification=\"inf\"/>", "", None)]
    #[case::no_id("<Objective NominalMagnification=\"20\"/>", "", None)]
    #[case::two_named(
        "<Objective ID=\"a\" NominalMagnification=\"10\"/><Objective ID=\"b\" NominalMagnification=\"40\"/>",
        "<ObjectiveSettings ID=\"b\"/>",
        Some(40.0)
    )]
    #[case::duplicate_ids(
        "<Objective ID=\"a\" NominalMagnification=\"10\"/><Objective ID=\"a\" NominalMagnification=\"40\"/>",
        "<ObjectiveSettings ID=\"a\"/>",
        Some(10.0)
    )]
    fn objectives(#[case] objs: &str, #[case] settings: &str, #[case] want: Option<f64>) {
        let xml =
            format!("<OME><Instrument>{objs}</Instrument><Image>{settings}<Pixels/></Image></OME>");
        let ome = parse(&xml, |_| 1).unwrap();
        assert_eq!(ome.objective_power(&ome.images[0]), want);
        let mut props = Properties::new();
        add_openslide_properties(&ome, &ome.images[0], &mut props);
        assert_eq!(
            props.get("openslide.objective-power").cloned(),
            want.map(fmt_f64)
        );
    }

    /// A plane in another file: its TiffData names a UUID that is not the document's.
    #[rstest]
    #[case::same(" UUID=\"urn:a\"", "<UUID> urn:a </UUID>", false)]
    #[case::other(" UUID=\"urn:a\"", "<UUID>urn:b</UUID>", true)]
    #[case::empty_uuid(" UUID=\"urn:a\"", "<UUID/>", false)]
    #[case::blank_uuid(" UUID=\"urn:a\"", "<UUID>  </UUID>", false)]
    #[case::document_without_uuid("", "<UUID>urn:b</UUID>", false)]
    #[case::no_uuid(" UUID=\"urn:a\"", "", false)]
    fn external_planes(#[case] root: &str, #[case] uuid: &str, #[case] external: bool) {
        let xml = format!(
            "<OME{root}><Image><Pixels><TiffData IFD=\"3\">{uuid}</TiffData></Pixels></Image></OME>"
        );
        let ome = parse(&xml, |_| 1).unwrap();
        assert_eq!((ome.images[0].ifd, ome.images[0].external), (3, external));
    }

    /// Properties of the first 64 images and 16 channels of each.
    #[test]
    fn property_limits() {
        let channels = "<Channel Name=\"c\"/>".repeat(20);
        let xml = format!(
            "<OME>{}</OME>",
            format!("<Image Name=\"i\"><Pixels>{channels}</Pixels></Image>").repeat(70)
        );
        let ome = parse(&xml, |_| 1).unwrap();
        assert_eq!(ome.images.len(), 70);
        let props = ome.properties(&Limits::DEFAULT).unwrap();
        assert!(props.contains_key("ome.image[63].Name"));
        assert!(!props.contains_key("ome.image[64].Name"));
        assert!(props.contains_key("ome.image[0].Pixels.Channel[15].Name"));
        assert!(!props.contains_key("ome.image[0].Pixels.Channel[16].Name"));
        assert_eq!(props.len(), 64 * (1 + 16));
    }

    /// Roots: OME in any namespace; not when OME is only mentioned. A prefixed root is not
    /// looked at (the quick test looks for `<OME`).
    #[rstest]
    #[case::prefixed("<o:OME xmlns:o=\"urn:x\"/>", false)]
    #[case::namespaced("<OME xmlns=\"urn:x\"/>", true)]
    #[case::comment_only("<Other><!--<OME--></Other>", false)]
    #[case::text_only("<Other>&lt;OME</Other>", false)]
    #[case::declaration("<?xml version=\"1.0\"?><OME/>", true)]
    #[case::lowercase("<ome/>", false)]
    fn roots(#[case] desc: &str, #[case] ome: bool) {
        assert_eq!(parse(desc, |_| 1).is_some(), ome);
    }
}
