//! An Excel workbook with one sheet, written as its rows arrive. An .xlsx file is a zip of XML files; the zip crate
//! has open advisories (see Cargo.toml), and one streamed entry needs little of the format.

use crate::error::{Error, Result};
use flate2::{Compression, Crc, CrcWriter, write::DeflateEncoder};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};

/// What Excel can hold in one sheet and one cell. A file over these opens as damaged, or with data missing.
const MAX_ROWS: u64 = 1_048_576;
const MAX_COLUMNS: usize = 16_384;
const MAX_CELL: usize = 32_767;
/// The digits a number keeps in Excel; the rest become zeros.
const MAX_DIGITS: usize = 15;

const PARTS: [(&str, &str); 4] = [
    (
        "[Content_Types].xml",
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
    ),
    (
        "xl/workbook.xml",
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
    ),
    (
        "xl/_rels/workbook.xml.rels",
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
    ),
];
const SHEET: &str = "xl/worksheets/sheet1.xml";
/// The first row (the column names) stays in view while the rest scrolls.
const SHEET_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews><sheetData>"#;
const SHEET_END: &str = "</sheetData></worksheet>";

/// How the values of a column are read, from its type.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    /// Text, even when a value looks like a number (a postcode, a phone number).
    Text,
    /// Any other type: a value that looks like a number is one.
    Other,
    /// Not known, as in a query's result. `12e5` may be an identifier, so it stays text.
    Unknown,
}

impl Kind {
    pub(crate) fn of(data_type: &str) -> Kind {
        let t = data_type.to_lowercase();
        if t.is_empty() {
            Kind::Unknown
        } else if ["char", "text", "string", "clob", "enum"].iter().any(|n| t.contains(n)) {
            Kind::Text
        } else {
            Kind::Other
        }
    }
}

/// Refuses a result that doesn't fit in a sheet below the row of column names.
pub(crate) fn check_rows(rows: u64) -> Result<()> {
    if rows < MAX_ROWS {
        return Ok(());
    }
    Err(Error::Excel(format!("a sheet holds {} rows at most; filter the rows, or export to CSV", MAX_ROWS - 1)))
}

/// Whether Excel keeps `v` as it is when it is stored as a number: no leading zeros and no more digits than it has.
fn is_number(v: &str, kind: Kind) -> bool {
    let digits = v.strip_prefix('-').unwrap_or(v);
    let (mantissa, exponent) = match digits.split_once(['e', 'E']) {
        Some((m, e)) if kind == Kind::Other => (m, Some(e.strip_prefix(['+', '-']).unwrap_or(e))),
        Some(_) => return false,
        None => (digits, None),
    };
    let (whole, fraction) = mantissa.split_once('.').map_or((mantissa, None), |(w, f)| (w, Some(f)));
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let significant = format!("{whole}{}", fraction.unwrap_or("").trim_end_matches('0'));
    kind != Kind::Text
        && all_digits(whole)
        && fraction.is_none_or(all_digits)
        && exponent.is_none_or(all_digits)
        && (whole == "0" || !whole.starts_with('0'))
        && significant.trim_start_matches('0').len() <= MAX_DIGITS
        && v.parse::<f64>().is_ok_and(|n| n == 0.0 || (1e-307..1e308).contains(&n.abs()))
}

/// The letters of a column, counted from 0: A, B, … Z, AA.
fn letters(mut i: usize) -> String {
    let mut s = String::new();
    loop {
        s.insert(0, char::from(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ"[i % 26]));
        if i < 26 {
            return s;
        }
        i = i / 26 - 1;
    }
}

/// `v` as XML text. Characters XML can't hold are written the way Excel does, `_x0001_`, and so is the underscore
/// of a text that already looks like that.
fn escape(out: &mut String, v: &str) {
    for (i, c) in v.char_indices() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' | '\n' => out.push(c),
            '\0'..='\x1f' | '\u{fffe}' | '\u{ffff}' => {
                let _ = write!(out, "_x{:04X}_", u32::from(c)); // writing to a String can't fail
            }
            '_' if is_escape(&v.as_bytes()[i..]) => out.push_str("_x005F_"),
            _ => out.push(c),
        }
    }
}

fn is_escape(s: &[u8]) -> bool {
    s.len() >= 7 && s[1] == b'x' && s[2..6].iter().all(u8::is_ascii_hexdigit) && s[6] == b'_'
}

/// The XML of one row; `n` counts from 1. NULL is a cell left out. `kinds` may be shorter than the row.
pub(crate) fn row<'a>(n: u64, cells: impl Iterator<Item = Option<&'a str>>, kinds: &[Kind]) -> Result<String> {
    let mut xml = format!("<row r=\"{n}\">");
    for (i, v) in cells.enumerate() {
        if i >= MAX_COLUMNS {
            return Err(Error::Excel(format!("a sheet holds {MAX_COLUMNS} columns at most; export to CSV")));
        }
        let Some(v) = v else { continue };
        let at = letters(i);
        // writing to a String can't fail
        if is_number(v, kinds.get(i).copied().unwrap_or(Kind::Unknown)) {
            let _ = write!(xml, "<c r=\"{at}{n}\"><v>{v}</v></c>");
            continue;
        }
        if v.len() > MAX_CELL && v.encode_utf16().count() > MAX_CELL {
            return Err(Error::Excel(format!(
                "the value in cell {at}{n} is longer than the {MAX_CELL} characters a cell holds; export to CSV"
            )));
        }
        let _ = write!(xml, "<c r=\"{at}{n}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">");
        escape(&mut xml, v);
        xml.push_str("</t></is></c>");
    }
    xml.push_str("</row>");
    Ok(xml)
}

/// The workbook being written. What is written to it goes into the sheet.
pub(crate) struct Workbook {
    sheet: CrcWriter<DeflateEncoder<BufWriter<File>>>,
    /// The zip's table of contents so far, and where the sheet's entry starts.
    directory: Vec<u8>,
    offset: usize,
}

/// The fields a zip entry's header shares with its line in the table of contents. `streamed`: compressed, with the
/// checksum and sizes after the data.
fn entry(streamed: bool, crc: u32, packed: u32, size: u32, name: &str) -> Vec<u8> {
    let (flags, method): (u16, u16) = if streamed { (8, 8) } else { (0, 0) };
    let mut h = Vec::new();
    // Version 2.0, and 1 January 1980 at midnight, the earliest date a zip can hold.
    for n in [20, flags, method, 0, 0x21] {
        h.extend(n.to_le_bytes());
    }
    for n in [crc, packed, size] {
        h.extend(n.to_le_bytes());
    }
    h.extend(u16::try_from(name.len()).unwrap_or_default().to_le_bytes()); // the names are the constants above
    h.extend([0, 0]);
    h
}

fn listed(directory: &mut Vec<u8>, entry: &[u8], offset: u32, name: &str) {
    directory.extend(b"PK\x01\x02\x14\x00");
    directory.extend(entry);
    directory.extend([0; 10]);
    directory.extend(offset.to_le_bytes());
    directory.extend(name.as_bytes());
}

/// Sizes in a zip are 32-bit (the 64-bit extension isn't written).
fn size(n: u64) -> std::io::Result<u32> {
    u32::try_from(n).map_err(|_| std::io::Error::other("the sheet is over 4 GB, too large for Excel; export to CSV"))
}

impl Workbook {
    pub(crate) fn new(mut out: BufWriter<File>) -> std::io::Result<Self> {
        let mut directory = vec![];
        let mut offset = 0;
        for (name, text) in PARTS {
            let mut crc = Crc::new();
            crc.update(text.as_bytes());
            let len = size(text.len() as u64)?;
            let head = entry(false, crc.sum(), len, len, name);
            listed(&mut directory, &head, size(offset as u64)?, name);
            for part in [b"PK\x03\x04", &head[..], name.as_bytes(), text.as_bytes()] {
                out.write_all(part)?;
                offset += part.len();
            }
        }
        for part in [b"PK\x03\x04", &entry(true, 0, 0, 0, SHEET)[..], SHEET.as_bytes()] {
            out.write_all(part)?;
        }
        let mut sheet = CrcWriter::new(DeflateEncoder::new(out, Compression::default()));
        sheet.write_all(SHEET_HEAD.as_bytes())?;
        Ok(Self { sheet, directory, offset })
    }

    /// Ends the sheet and writes the zip's table of contents.
    pub(crate) fn finish(mut self) -> std::io::Result<BufWriter<File>> {
        self.sheet.write_all(SHEET_END.as_bytes())?;
        let crc = self.sheet.crc().sum();
        let mut deflate = self.sheet.into_inner();
        deflate.try_finish()?;
        let (full, packed) = (size(deflate.total_in())?, size(deflate.total_out())?);
        let mut out = deflate.finish()?;
        out.write_all(b"PK\x07\x08")?;
        for n in [crc, packed, full] {
            out.write_all(&n.to_le_bytes())?;
        }
        let head = entry(true, crc, packed, full, SHEET);
        listed(&mut self.directory, &head, size(self.offset as u64)?, SHEET);
        // The entry's header (4 + 26 bytes), its name, the data and the 16 bytes just written.
        let end = size((self.offset + 30 + SHEET.len() + 16) as u64 + u64::from(packed))?;
        out.write_all(&self.directory)?;
        out.write_all(b"PK\x05\x06\0\0\0\0\x05\0\x05\0")?; // 5 entries: PARTS and the sheet
        out.write_all(&size(self.directory.len() as u64)?.to_le_bytes())?;
        out.write_all(&end.to_le_bytes())?;
        out.write_all(&[0, 0])?;
        Ok(out)
    }
}

impl Write for Workbook {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        size(self.sheet.get_ref().total_in())?;
        self.sheet.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sheet.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, check_rows, letters, row};

    fn cells(values: &[Option<&str>], kinds: &[Kind]) -> String {
        row(2, values.iter().copied(), kinds).unwrap()
    }

    #[test]
    fn numbers_excel_would_change_should_stay_text() {
        let number =
            |v: &str, kind| cells(&[Some(v)], &[kind]) == format!("<row r=\"2\"><c r=\"A2\"><v>{v}</v></c></row>");
        for v in ["0", "-12.50", "0.001", "123456789012345", "1.00000000000000000000"] {
            assert!(number(v, Kind::Unknown), "{v}");
        }
        for v in ["007", "1234567890123456", "+1", ".5", "5.", "1.2.3", "", "-", "NaN", "12e5", "1,5", "0x1F", " 1"] {
            assert!(!number(v, Kind::Unknown), "{v}");
        }
        assert!(number("1.5e+20", Kind::Other));
        assert!(!number("1e999", Kind::Other));
        assert!(!number("12345", Kind::Text));
    }

    #[test]
    fn kind_should_follow_the_column_type() {
        assert_eq!(Kind::of("character varying(20)"), Kind::Text);
        assert_eq!(Kind::of("NVARCHAR"), Kind::Text);
        assert_eq!(Kind::of("numeric(10,2)"), Kind::Other);
        assert_eq!(Kind::of(""), Kind::Unknown);
    }

    #[test]
    fn text_should_be_escaped_and_null_left_out() {
        assert_eq!(
            cells(&[None, Some("a<b & \"c\"\u{1}\r\n_x0041_ _x"), Some("")], &[]),
            "<row r=\"2\"><c r=\"B2\" t=\"inlineStr\"><is><t xml:space=\"preserve\">a&lt;b &amp; \"c\"_x0001__x000D_\n\
             _x005F_x0041_ _x</t></is></c><c r=\"C2\" t=\"inlineStr\"><is><t xml:space=\"preserve\"></t></is></c></row>"
        );
    }

    #[test]
    fn columns_should_count_past_z() {
        assert_eq!([0, 25, 26, 701, 702, 16_383].map(letters), ["A", "Z", "AA", "ZZ", "AAA", "XFD"]);
    }

    #[test]
    fn what_a_sheet_cannot_hold_should_be_refused() {
        assert!(check_rows(1_048_575).is_ok());
        assert!(check_rows(1_048_576).is_err());
        let long = "é".repeat(32_767);
        assert!(row(1, [Some(long.as_str())].into_iter(), &[]).is_ok());
        let err = row(1, [None, Some(format!("{long}x").as_str())].into_iter(), &[]).unwrap_err();
        assert!(err.to_string().contains("cell B1"), "{err}");
        assert!(row(1, std::iter::repeat_n(None, 16_385), &[]).is_err());
    }
}
