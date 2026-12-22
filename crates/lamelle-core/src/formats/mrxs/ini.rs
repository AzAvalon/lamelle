//! `Slidedat.ini`: sections of key = value pairs, read with typed accessors.

use std::{collections::BTreeMap, ops::RangeInclusive};

use crate::{
    core::error::{CorruptKind, Result, corrupt},
    formats::properties::MAX_NAME_BYTES,
};

pub(super) type Ini = BTreeMap<String, BTreeMap<String, String>>;

/// The sections of `text`. A key whose name with its section's passes [`MAX_NAME_BYTES`] is left
/// out: each property repeats the name of its section.
pub(super) fn parse_ini(text: &str) -> Ini {
    let mut ini = Ini::new();
    let mut group = String::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if let Some(g) = l.strip_prefix('[').and_then(|g| g.strip_suffix(']')) {
            group = g.to_string();
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let k = k.trim();
            if !k.is_empty() && group.len() + k.len() <= MAX_NAME_BYTES {
                ini.entry(group.clone())
                    .or_default()
                    .insert(k.to_string(), v.trim().to_string());
            }
        }
    }
    ini
}

pub(super) struct IniView<'a>(pub(super) &'a Ini);

impl IniView<'_> {
    pub(super) fn get(&self, g: &str, k: &str) -> Result<&str> {
        self.0
            .get(g)
            .and_then(|m| m.get(k))
            .map(String::as_str)
            .ok_or_else(|| corrupt(CorruptKind::Other, format!("MRXS: [{g}] {k} missing")))
    }
    pub(super) fn opt(&self, g: &str, k: &str) -> Option<&str> {
        self.0.get(g).and_then(|m| m.get(k)).map(String::as_str)
    }
    pub(super) fn int(&self, g: &str, k: &str) -> Result<i64> {
        self.get(g, k)?.parse().map_err(|_| {
            corrupt(
                CorruptKind::Other,
                format!("MRXS: [{g}] {k} not an integer"),
            )
        })
    }
    /// An integer within `range` (values sizing loops and buffers at open), as a `T`: the
    /// range lies within `T`'s.
    pub(super) fn int_in<T: TryFrom<i64>>(
        &self,
        g: &str,
        k: &str,
        range: RangeInclusive<i64>,
    ) -> Result<T> {
        let v = self.int(g, k)?;
        match T::try_from(v) {
            Ok(t) if range.contains(&v) => Ok(t),
            _ => Err(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "MRXS: [{g}] {k} = {v}, not in {}..={}",
                    range.start(),
                    range.end()
                ),
            )),
        }
    }
    pub(super) fn float(&self, g: &str, k: &str) -> Result<f64> {
        self.get(g, k)?
            .parse()
            .map_err(|_| corrupt(CorruptKind::Other, format!("MRXS: [{g}] {k} not a number")))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn kv(ini: &Ini) -> Vec<(String, String, String)> {
        ini.iter()
            .flat_map(|(g, m)| {
                m.iter()
                    .map(move |(k, v)| (g.clone(), k.clone(), v.clone()))
            })
            .collect()
    }

    fn t(g: &str, k: &str, v: &str) -> (String, String, String) {
        (g.into(), k.into(), v.into())
    }

    #[rstest]
    #[case::bom_and_crlf("\u{feff}[G]\r\nA = 1\r\n", vec![t("G", "A", "1")])]
    #[case::comments("# c\n; c\n[G]\n#A=1\n;B=2\nC=3", vec![t("G", "C", "3")])]
    #[case::before_any_group("A=1\n[G]\nB=2", vec![t("", "A", "1"), t("G", "B", "2")])]
    #[case::value_with_equals("[G]\nA=b=c", vec![t("G", "A", "b=c")])]
    #[case::empty_value("[G]\nA=", vec![t("G", "A", "")])]
    #[case::empty_key("[G]\n = 5\nB=1", vec![t("G", "B", "1")])]
    #[case::no_equals("[G]\njust text\nB=1", vec![t("G", "B", "1")])]
    #[case::last_value_wins("[G]\nA=1\nA=2", vec![t("G", "A", "2")])]
    #[case::groups_merge("[G]\nA=1\n[H]\nB=2\n[G]\nC=3", vec![t("G", "A", "1"), t("G", "C", "3"), t("H", "B", "2")])]
    #[case::bracket_inside("[a]b]\nA=1", vec![t("a]b", "A", "1")])]
    #[case::not_a_group("[G\nA=1", vec![t("", "A", "1")])]
    #[case::empty_group("[]\nA=1", vec![t("", "A", "1")])]
    #[case::indented("  [G]  \n\tA\t=\t1\t", vec![t("G", "A", "1")])]
    #[case::unicode("[G]\nSLIDE_ID=\u{e9}\u{1f52c}", vec![t("G", "SLIDE_ID", "\u{e9}\u{1f52c}")])]
    #[case::bom_inside("[G]\n\u{feff}A=1", vec![t("G", "\u{feff}A", "1")])]
    #[case::empty("", vec![])]
    fn parsing(#[case] text: &str, #[case] want: Vec<(String, String, String)>) {
        assert_eq!(kv(&parse_ini(text)), want);
    }

    /// The name of a section is repeated in each of its properties: past [`MAX_NAME_BYTES`],
    /// its keys are left out, and those of the other sections kept.
    #[test]
    fn keys_of_long_sections_are_left_out() {
        let read = |n: usize| {
            let long = "s".repeat(n);
            kv(&parse_ini(&format!("[{long}]\nA=1\nB=2\n[G]\nC=3"))).len()
        };
        assert_eq!(read(MAX_NAME_BYTES - 1), 3);
        assert_eq!(read(MAX_NAME_BYTES), 1);
        assert_eq!(read(500_000), 1);
    }

    fn view(v: &str) -> Ini {
        parse_ini(&format!("[G]\nK={v}\n"))
    }

    #[rstest]
    #[case::plain("42", Ok(42))]
    #[case::plus("+7", Ok(7))]
    #[case::negative("-3", Ok(-3))]
    #[case::max("9223372036854775807", Ok(i64::MAX))]
    #[case::past_max("9223372036854775808", Err("MRXS: [G] K not an integer"))]
    #[case::fraction("5.0", Err("MRXS: [G] K not an integer"))]
    #[case::hex("0x10", Err("MRXS: [G] K not an integer"))]
    #[case::empty("", Err("MRXS: [G] K not an integer"))]
    #[case::inner_space("1 0", Err("MRXS: [G] K not an integer"))]
    fn integers(#[case] v: &str, #[case] want: std::result::Result<i64, &str>) {
        let ini = view(v);
        match want {
            Ok(n) => assert_eq!(IniView(&ini).int("G", "K").unwrap(), n),
            Err(m) => assert_eq!(
                IniView(&ini).int("G", "K").unwrap_err().to_string(),
                format!("corrupt file: {m}")
            ),
        }
    }

    #[rstest]
    #[case::low("1", Ok(1))]
    #[case::high("32", Ok(32))]
    #[case::below("0", Err("MRXS: [G] K = 0, not in 1..=32"))]
    #[case::above("33", Err("MRXS: [G] K = 33, not in 1..=32"))]
    #[case::min(
        "-9223372036854775808",
        Err("MRXS: [G] K = -9223372036854775808, not in 1..=32")
    )]
    fn integers_in_range(#[case] v: &str, #[case] want: std::result::Result<i64, &str>) {
        let ini = view(v);
        let r = IniView(&ini).int_in::<i64>("G", "K", 1..=32);
        match want {
            Ok(n) => assert_eq!(r.unwrap(), n),
            Err(m) => assert_eq!(r.unwrap_err().to_string(), format!("corrupt file: {m}")),
        }
    }

    #[rstest]
    #[case::plain("0.25", Some(0.25))]
    #[case::integer("3", Some(3.0))]
    #[case::exponent("1e-3", Some(0.001))]
    #[case::comma("0,25", None)]
    #[case::text("abc", None)]
    #[case::empty("", None)]
    fn numbers(#[case] v: &str, #[case] want: Option<f64>) {
        let ini = view(v);
        let r = IniView(&ini).float("G", "K");
        match want {
            Some(x) => assert_eq!(r.unwrap(), x),
            None => assert_eq!(
                r.unwrap_err().to_string(),
                "corrupt file: MRXS: [G] K not a number"
            ),
        }
    }

    /// What `float` lets through: Rust's float syntax, special values included.
    #[rstest]
    #[case::nan("NaN")]
    #[case::infinity("inf")]
    #[case::minus_infinity("-infinity")]
    fn special_numbers_parse(#[case] v: &str) {
        let ini = view(v);
        assert!(!IniView(&ini).float("G", "K").unwrap().is_finite());
    }

    #[test]
    fn missing_groups_and_keys() {
        let ini = view("1");
        let v = IniView(&ini);
        assert_eq!(v.get("G", "K").unwrap(), "1");
        assert_eq!(v.opt("G", "K"), Some("1"));
        assert_eq!(v.opt("G", "k"), None);
        assert_eq!(v.opt("H", "K"), None);
        for (g, k) in [("G", "X"), ("H", "K"), ("g", "K")] {
            assert_eq!(
                v.get(g, k).unwrap_err().to_string(),
                format!("corrupt file: MRXS: [{g}] {k} missing")
            );
            assert!(v.int(g, k).unwrap_err().to_string().ends_with("missing"));
            assert!(v.float(g, k).unwrap_err().to_string().ends_with("missing"));
        }
    }
}
